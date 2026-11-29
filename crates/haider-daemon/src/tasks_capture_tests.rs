//! Platform-neutral ownership tests for the foreground/task output seam.
use std::sync::Arc;
use tokio::time::timeout;

/// A turn output callback can still be awaiting its old sink at handoff.
struct DelayedForegroundSink {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
impl DelayedForegroundSink {
    async fn closed_after_release(&self) -> haider_tools::ToolResult<()> {
        self.started.notify_one();
        self.release.notified().await;
        Err(haider_tools::ToolError::Runtime {
            message: "foreground turn output closed".into(),
        })
    }
}
#[async_trait::async_trait]
impl haider_tools::CommandOutputSink for DelayedForegroundSink {
    async fn emit(
        &self,
        _call_id: &str,
        _delta: haider_protocol::item::ItemDelta,
    ) -> haider_tools::ToolResult<()> {
        self.closed_after_release().await
    }
    async fn finish(&self, _call_id: &str) -> haider_tools::ToolResult<()> {
        self.closed_after_release().await
    }
}

#[tokio::test]
async fn autobackground_inflight_foreground_delivery_failure_respects_transferred_ownership()
-> Result<(), String> {
    use base64::Engine as _;
    use haider_tools::CommandOutputSink as _;
    for finish in [false, true] {
        for transfer in [false, true] {
            let started = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let capture = Arc::new(crate::tasks::TaskCapture::new(DelayedForegroundSink {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            }));
            let delivery = tokio::spawn({
                let capture = Arc::clone(&capture);
                async move {
                    if finish {
                        capture.finish("inflight-call").await
                    } else {
                        capture
                            .emit(
                                "inflight-call",
                                haider_protocol::item::ItemDelta::CommandOutput {
                                    stream: haider_protocol::item::OutputStream::Stdout,
                                    chunk_b64: base64::engine::general_purpose::STANDARD
                                        .encode(b"before\n"),
                                },
                            )
                            .await
                    }
                }
            });
            timeout(haider_platform::TEST_WAIT_TIMEOUT, started.notified())
                .await
                .map_err(|error| {
                    format!("foreground sink is already awaiting delivery: {error}")
                })?;
            if transfer {
                capture.detached.detach();
            }
            release.notify_one();
            let result = timeout(haider_platform::TEST_WAIT_TIMEOUT, delivery)
                .await
                .map_err(|error| format!("delivery settles: {error}"))?
                .map_err(|error| format!("delivery task: {error}"))?;
            assert_eq!(
                result.is_ok(),
                transfer,
                "only a transferred task ignores its former foreground sink failure: finish={finish}"
            );
            if !finish {
                let mut output = haider_tools::lock_task_output(&capture.output);
                output.finish_streams();
                assert_eq!(
                    output.retained(),
                    b"before\n",
                    "the task retains the in-flight output exactly once"
                );
            }
        }
    }
    Ok(())
}

/// Poll directly so this regression has no timer or scheduling tolerance.
#[test]
fn autobackground_inflight_foreground_delivery_does_not_wait_for_old_sink() {
    use base64::Engine as _;
    use haider_tools::CommandOutputSink as _;
    use std::future::Future as _;
    use std::task::{Context, Poll, Waker};

    for finish in [false, true] {
        let started = Arc::new(tokio::sync::Notify::new());
        let capture = crate::tasks::TaskCapture::new(DelayedForegroundSink {
            started: Arc::clone(&started),
            release: Arc::new(tokio::sync::Notify::new()),
        });
        let mut delivery = Box::pin(async {
            if finish {
                capture.finish("pending-call").await
            } else {
                capture
                    .emit(
                        "pending-call",
                        haider_protocol::item::ItemDelta::CommandOutput {
                            stream: haider_protocol::item::OutputStream::Stdout,
                            chunk_b64: base64::engine::general_purpose::STANDARD
                                .encode(b"before\n"),
                        },
                    )
                    .await
            }
        });
        let mut context = Context::from_waker(Waker::noop());
        assert!(
            delivery.as_mut().poll(&mut context).is_pending(),
            "foreground delivery must await its sink before handoff"
        );
        assert!(
            Box::pin(started.notified())
                .as_mut()
                .poll(&mut context)
                .is_ready(),
            "the original sink must already be pending"
        );
        capture.detached.detach();
        assert!(
            matches!(delivery.as_mut().poll(&mut context), Poll::Ready(Ok(()))),
            "handoff releases a pending foreground callback without releasing its old sink: finish={finish}"
        );
        drop(delivery);
        let mut output = haider_tools::lock_task_output(&capture.output);
        output.finish_streams();
        assert_eq!(
            output.retained(),
            if finish {
                b"".as_slice()
            } else {
                b"before\n".as_slice()
            },
            "handoff keeps captured bytes exactly once"
        );
    }
}
