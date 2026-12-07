//! Counts the connected outputs with wlr-output-management, so that emulation can be
//! reported as disabled while there is nothing to show the cursor on.

use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::task::{Context, Poll, ready};

use tokio::io::unix::AsyncFd;
use wayland_client::{
    Connection, Dispatch, DispatchError, EventQueue, Proxy, QueueHandle, backend::WaylandError,
    event_created_child, globals::GlobalList,
};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1 as OutputHead},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1 as OutputManager},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1 as OutputMode},
};

use crate::error::{EmulationError, WlrootsEmulationCreationError};

pub(super) struct Outputs {
    /// output management events have their own queue
    queue: EventQueue<Heads>,
    heads: Heads,
    /// whether emulation was last reported as active
    active: bool,
    /// wayland socket, to read events
    fd: AsyncFd<OwnedFd>,
}

/// number of connected outputs, whether powered or not
struct Heads(usize);

impl Outputs {
    /// `None` without wlr-output-management
    pub(super) fn new(
        conn: &Connection,
        globals: &GlobalList,
    ) -> Result<Option<Self>, WlrootsEmulationCreationError> {
        let mut queue = conn.new_event_queue();
        // DPMS off removes the `wl_output` global in sway, so count heads instead
        if let Err(e) = globals.bind::<OutputManager, _, _>(&queue.handle(), 1..=3, ()) {
            log::warn!("wlr-output-management unavailable: {e}");
            return Ok(None);
        }
        // the initial heads
        let mut heads = Heads(0);
        queue.roundtrip(&mut heads)?;
        let fd = AsyncFd::new(conn.as_fd().try_clone_to_owned()?)?;
        Ok(Some(Self {
            queue,
            heads,
            active: true,
            fd,
        }))
    }

    /// Resolves once the first output is connected or the last one is disconnected.
    /// Reading the socket also queues the events of the connection's other queue, so
    /// `dispatch_other` dispatches them.
    pub(super) fn poll_active(
        &mut self,
        cx: &mut Context<'_>,
        mut dispatch_other: impl FnMut() -> Result<usize, DispatchError>,
    ) -> Poll<Result<bool, EmulationError>> {
        loop {
            dispatch_other()?;
            // reading only queues events, prepare_read doesn't check for them
            self.queue.dispatch_pending(&mut self.heads)?;
            let active = self.heads.0 > 0;
            if active != self.active {
                self.active = active;
                log::info!(
                    "wlroots: {} outputs, emulation active: {active}",
                    self.heads.0
                );
                return Poll::Ready(Ok(active));
            }
            let Some(read) = self.queue.prepare_read() else {
                continue;
            };
            let mut ready = ready!(self.fd.poll_read_ready(cx))?;
            match read.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    ready.clear_ready()
                }
                Err(e) => return Poll::Ready(Err(e.into())),
            }
        }
    }
}

impl Dispatch<OutputManager, ()> for Heads {
    fn event(
        heads: &mut Self,
        _: &OutputManager,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_output_manager_v1::Event::Head { .. } = event {
            heads.0 += 1;
        }
    }

    event_created_child!(Heads, OutputManager, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (OutputHead, ()),
    ]);
}

impl Dispatch<OutputHead, ()> for Heads {
    fn event(
        heads: &mut Self,
        head: &OutputHead,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // a head is finished once its output is disconnected
        if let zwlr_output_head_v1::Event::Finished = event {
            heads.0 = heads.0.saturating_sub(1);
            if head.version() >= 3 {
                head.release();
            }
        }
    }

    event_created_child!(Heads, OutputHead, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (OutputMode, ()),
    ]);
}

impl Dispatch<OutputMode, ()> for Heads {
    fn event(
        _: &mut Self,
        mode: &OutputMode,
        event: zwlr_output_mode_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_output_mode_v1::Event::Finished = event {
            if mode.version() >= 3 {
                mode.release();
            }
        }
    }
}
