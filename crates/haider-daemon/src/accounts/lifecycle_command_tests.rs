//! Successful handler replies remain conditional on command completion.
#![allow(clippy::expect_used)]
use super::*;
use crate::accounts::accounts_tests::{
    channel_sink, memory_accounts, open_store, test_provider_registry, test_store_dir,
};

#[tokio::test]
async fn captured_success_does_not_escape_a_failed_completion() {
    let dir = test_store_dir();
    let store = open_store(dir.path()).await;
    let accounts = memory_accounts();
    let providers = test_provider_registry();
    for failed in [false, true] {
        let outcome = || {
            if failed {
                Err(HaiderError::new(
                    ErrorCode::Internal,
                    "synthetic lifecycle completion failure",
                    false,
                ))
            } else {
                Ok(())
            }
        };
        let (mut sender, mut result) = tokio::sync::oneshot::channel::<Result<u8, HaiderError>>();
        let mut completion = Completion::default();
        completion.result(&mut sender, std::convert::identity);
        sender.send(Ok(7)).expect("handler success");
        assert!(
            matches!(
                result.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "a handler reply waits for lifecycle completion"
        );
        completion
            .complete(outcome(), &store, None, &accounts, &providers)
            .await;
        assert_eq!(
            result.await.expect("completion reply").is_err(),
            failed,
            "captured success cannot precede or ignore failed completion"
        );

        let (sink, mut frames) = channel_sink();
        let mut route = LoginRoute {
            request_id: haider_rpc::RequestId::new("completion-port"),
            sink,
        };
        let mut completion = Completion::default();
        completion.route(&mut route);
        route
            .sink
            .try_send(WireFrame::Response {
                request_id: route.request_id.clone(),
                body: ResponseBody::AccountSourceList {
                    sources: Vec::new(),
                },
            })
            .expect("handler frame");
        assert!(
            matches!(
                frames.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "a success frame waits for lifecycle completion"
        );
        completion
            .complete(outcome(), &store, None, &accounts, &providers)
            .await;
        let response = frames.recv().await.expect("completion frame");
        assert_eq!(
            matches!(
                response,
                WireFrame::Response {
                    body: ResponseBody::Error { .. },
                    ..
                }
            ),
            failed,
            "a success frame cannot precede or ignore failed completion"
        );
    }
    store.close().await.expect("close synthetic store");
}
