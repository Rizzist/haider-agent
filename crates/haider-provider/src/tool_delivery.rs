//! Request-local proof for a tool result. A prepared view or an attempt
//! record can exist without a send. Inspect the final adapter body and
//! require the HTTP client to consume the entire body and open the stream.

use crate::{ProviderError, ProviderStream};
use serde_json::Value;
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct PendingToolResult {
    call_id: String,
    digest: blake3::Hash,
    uploaded: Option<Arc<AtomicBool>>,
}

impl PendingToolResult {
    pub fn new(call_id: &str, preview: &str) -> Self {
        Self {
            call_id: call_id.to_owned(),
            digest: blake3::hash(preview.as_bytes()),
            uploaded: None,
        }
    }
}

tokio::task_local! {
    static WATCHED: RefCell<Vec<PendingToolResult>>;
}

pub async fn open_with_tool_results(
    pending: Vec<PendingToolResult>,
    open: impl Future<Output = Result<ProviderStream, ProviderError>>,
) -> Result<(ProviderStream, Vec<String>), ProviderError> {
    if pending.is_empty() {
        return open.await.map(|stream| (stream, Vec::new()));
    }
    WATCHED
        .scope(RefCell::new(pending), async {
            let stream = open.await?;
            let delivered = WATCHED.with(|watch| {
                watch
                    .take()
                    .into_iter()
                    .filter(|item| {
                        item.uploaded
                            .as_ref()
                            .is_some_and(|flag| flag.load(Ordering::Acquire))
                    })
                    .map(|item| item.call_id)
                    .collect()
            });
            Ok((stream, delivered))
        })
        .await
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// Shared only with the producer of this attempt's matching request body.
/// Cancellation, a dropped body and the idle clock resuming are not sends.
pub(super) fn upload_marker() -> Option<Arc<AtomicBool>> {
    WATCHED
        .try_with(|watch| watch.borrow().iter().find_map(|item| item.uploaded.clone()))
        .ok()
        .flatten()
}

pub(super) fn observe_body(body: &Value) {
    let _ = WATCHED.try_with(|watch| {
        let mut pending = watch.borrow_mut();
        // A transport fallback can render a second body. Only its own
        // results count, never the union of attempted bodies.
        for item in pending.iter_mut() {
            item.uploaded = None;
        }
        let uploaded = Arc::new(AtomicBool::new(false));
        let mut observe = |id: Option<&str>, text: &Value| {
            if let Some(text) = text.as_str() {
                let digest = blake3::hash(text.as_bytes());
                for item in pending.iter_mut() {
                    if id.is_none_or(|id| id == item.call_id) && item.digest == digest {
                        item.uploaded = Some(Arc::clone(&uploaded));
                    }
                }
            }
        };
        for message in rows(&body["messages"])
            .iter()
            .rev()
            .take_while(|m| m["role"] != "assistant")
        {
            if message["role"] == "tool"
                && let Some(id) = message["tool_call_id"].as_str()
            {
                observe(Some(id), &message["content"]);
            }
            for block in rows(&message["content"]) {
                if block["type"] == "tool_result"
                    && let Some(id) = block["tool_use_id"].as_str()
                {
                    observe(Some(id), &block["content"]);
                }
            }
        }
        for item in rows(&body["input"])
            .iter()
            .rev()
            .take_while(|m| m["type"] != "function_call" && m["role"] != "assistant")
        {
            if item["type"] == "function_call_output"
                && let Some(id) = item["call_id"].as_str()
            {
                observe(Some(id), &item["output"]);
            }
        }
        // Gemini carries the function name and result, without the local call ID.
        for content in rows(&body["contents"])
            .iter()
            .rev()
            .take_while(|m| m["role"] != "model")
        {
            for part in rows(&content["parts"]) {
                observe(None, &part["functionResponse"]["response"]["result"]);
            }
        }
    });
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use serde_json::json;

    const FULL: &str = "refusal\n1: α\r\n2: text\n";

    fn pending() -> Vec<PendingToolResult> {
        vec![PendingToolResult::new("one", FULL)]
    }

    fn stream() -> ProviderStream {
        tokio::sync::mpsc::channel(1).1.into()
    }

    fn chat() -> Value {
        json!({"messages":[{"role":"tool","tool_call_id":"one","content":FULL}]})
    }

    async fn attempt(bodies: Vec<Value>) -> Vec<String> {
        open_with_tool_results(pending(), async {
            for body in bodies {
                let bytes = crate::serialize_json_body(body)?;
                let mut chunks = crate::request_upload::chunks(bytes, None);
                while chunks.next().await.is_some() {}
            }
            Ok(stream())
        })
        .await
        .expect("opened")
        .1
    }

    #[tokio::test]
    async fn delivery_requires_a_complete_result_in_the_final_body() {
        assert!(attempt(vec![]).await.is_empty(), "no request went out");
        let (_, unsent) = open_with_tool_results(pending(), async {
            let _bytes = crate::serialize_json_body(chat())?;
            Ok(stream())
        })
        .await
        .expect("local result");
        assert!(
            unsent.is_empty(),
            "serialization alone cannot count as a send"
        );
        let (_, delivered) = open_with_tool_results(pending(), async {
            let mut body = chat();
            body["context"] = json!("x".repeat(128 * 1024));
            let bytes = crate::serialize_json_body(body)?;
            let mut chunks = crate::request_upload::chunks(bytes, None);
            assert!(chunks.next().await.is_some());
            drop(chunks);
            Ok(stream())
        })
        .await
        .expect("early response");
        assert!(delivered.is_empty(), "only part of the body went out");
        let shortened =
            json!({"messages":[{"role":"tool","tool_call_id":"one","content":"refusal\n1: α"}]});
        for body in [
            shortened.clone(),
            json!({"messages":[chat()["messages"][0],{"role":"assistant"},shortened["messages"][0]]}),
            json!({"messages":[{"role":"user","content":FULL}]}),
            json!({"messages":[{"role":"tool","tool_call_id":"other","content":FULL}]}),
            json!({"contents":[],"cachedContent":"reference"}),
        ] {
            assert!(attempt(vec![body]).await.is_empty());
        }
        assert!(attempt(vec![chat(), shortened]).await.is_empty());
    }

    #[tokio::test]
    async fn stop_or_open_error_cannot_carry_delivery_into_a_retry_or_provider_switch() {
        let mut stopped = Box::pin(open_with_tool_results(pending(), async {
            let bytes = crate::serialize_json_body(chat())?;
            let mut chunks = crate::request_upload::chunks(bytes, None);
            while chunks.next().await.is_some() {}
            std::future::pending().await
        }));
        tokio::select! {
            biased;
            _ = &mut stopped => panic!("must be waiting to open"),
            () = std::future::ready(()) => {}
        }
        drop(stopped);
        let failed = open_with_tool_results(pending(), async {
            let bytes = crate::serialize_json_body(chat())?;
            let mut chunks = crate::request_upload::chunks(bytes, None);
            while chunks.next().await.is_some() {}
            Err(ProviderError::new(
                crate::ProviderErrorKind::Internal,
                "failed to open",
            ))
        })
        .await;
        assert!(failed.is_err());
        assert!(attempt(vec![json!({"input":[]})]).await.is_empty());
        for body in [
            chat(),
            json!({"input":[{"type":"function_call_output","call_id":"one","output":FULL}]}),
            json!({"contents":[{"parts":[{"functionResponse":{"response":{"result":FULL}}}]}]}),
            json!({"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"one","content":FULL}]}]}),
        ] {
            assert_eq!(attempt(vec![body]).await, ["one"]);
        }
    }
}
