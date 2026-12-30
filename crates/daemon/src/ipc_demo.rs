//! Opt-in control event and viewport fixtures for the daemon IPC tests.

use std::future::Future;
use std::io;
use std::time::Duration;

use core_protocol::{ServerEvent, TaskTicket, TicketDiff, TicketLane, TicketTelemetry};
use daemon::local_ipc::EventPublisher;
use daemon::local_ipc::viewport::ViewportRegistry;

pub(super) fn seed_viewport(registry: &ViewportRegistry) -> io::Result<()> {
    let input = registry.register("AFM-13", 6, 80)?;
    input.feed(b"\x1b[32m   Compiling viewport-fixture v0.1.0\x1b[0m\r\n")
}

pub(super) async fn run(
    publisher: EventPublisher,
    shutdown: impl Future<Output = io::Result<&'static str>>,
) -> io::Result<&'static str> {
    tokio::pin!(shutdown);
    tokio::select! {
        biased;
        reason = &mut shutdown => reason,
        result = publish(&publisher) => {
            result?;
            shutdown.await
        }
    }
}

async fn publish(publisher: &EventPublisher) -> io::Result<()> {
    for (clients, title) in [
        (3, "IPC demo: three clients connected"),
        (2, "IPC demo: one client disconnected"),
    ] {
        while publisher.client_count() != clients {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        publisher.publish(ServerEvent::TicketUpdated {
            ticket: TaskTicket {
                worktree_path: None,
                detached: false,
                id: "AFM-9".into(),
                parent_id: None,
                title: title.into(),
                harness_id: "codex".into(),
                branch_name: "afm-9/local-ipc".into(),
                lane: TicketLane::Working {
                    activity_summary: None,
                },
                diff: TicketDiff {
                    added: 0,
                    removed: 0,
                    files_changed: 0,
                },
                telemetry: TicketTelemetry {
                    cost_usd: 0.0,
                    cache_hit_ratio: 0.0,
                },
            },
        })?;
    }
    Ok(())
}
