//! Hears what a server on the web says between requests: that its tools have changed, or that it
//! wants to ask the user something.

use super::{McpClient, McpTransport, ServerSays};
use crate::llm::transport::LlmError;
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// After this much silence, the connection is made anew.
const SILENCE: u64 = 300;
/// A server that hangs up at once this often is left alone.
const MAX_QUICK_ENDS: u32 = 5;

impl McpClient {
    /// Whether the server has something to say for which this is needed. One without a session
    /// cannot tell who it would say it to.
    fn has_news(&self) -> bool {
        let McpTransport::Http { session, .. } = &self.transport else {
            return false;
        };
        let changes = self.tells_changes.load(Ordering::Relaxed);
        match self.stateless.load(Ordering::Relaxed) {
            true => changes,
            false => session.lock().unwrap().is_some() && (changes || self.inbox.may_ask),
        }
    }

    /// Listens on a thread of its own until the client is dropped.
    pub(super) fn listen(self: &Arc<Self>) {
        if !self.has_news() {
            return;
        }
        let client = Arc::downgrade(self);
        let gone = self.gone.clone();
        std::thread::spawn(move || {
            let _until_gone = crate::turn::join(Some(gone));
            let mut quick_ends = 0;
            let mut missed_some = false;
            while quick_ends < MAX_QUICK_ENDS && !crate::turn::stopped() {
                let started = Instant::now();
                if !listen_once(&client, missed_some) {
                    return;
                }
                missed_some = true;
                match started.elapsed() > Duration::from_secs(5) {
                    true => quick_ends = 0,
                    false => quick_ends += 1,
                }
                crate::turn::sleep(Duration::from_secs(1 << quick_ends));
            }
        });
    }
}

/// Returns whether it makes sense to try again.
fn listen_once(client: &Weak<McpClient>, missed_some: bool) -> bool {
    // Only holds the client while there is something to do, so that it can be dropped.
    let Some(strong) = client.upgrade() else {
        return false;
    };
    let McpTransport::Http { url, transport, .. } = &strong.transport else {
        return false;
    };
    let (url, transport) = (url.clone(), transport.clone());
    let stateless = strong.stateless.load(Ordering::Relaxed);
    let request = stateless.then(|| strong.subscription());
    let body = request.map(|request| request.to_string().into_bytes());
    let Ok(headers) = strong.headers("subscriptions/listen", None) else {
        return false;
    };
    if missed_some {
        // What was said in between is lost.
        strong.inbox.tools_changed.store(true, Ordering::Release);
        strong.inbox.prompts_changed.store(true, Ordering::Release);
    }
    drop(strong);

    let mut says = ServerSays::default();
    let headers: Vec<(&str, &str)> = headers
        .iter()
        .filter(|(name, _)| stateless || name != "Content-Type")
        .map(|(name, value)| match (stateless, name.as_str()) {
            (false, "Accept") => ("Accept", "text/event-stream"),
            _ => (name.as_str(), value.as_str()),
        })
        .collect();
    let method = if stateless { "POST" } else { "GET" };
    let answered = transport.send_raw_stream(
        method,
        &url,
        &headers,
        body.as_deref(),
        SILENCE,
        &mut |chunk| {
            for message in says.read(chunk) {
                let Some(client) = client.upgrade() else {
                    return Err(LlmError::Transport("nobody listens any more".into()));
                };
                client.hear(&message);
            }
            Ok(())
        },
    );
    match answered {
        Ok((200..=299, _)) => true,
        // The session is over. The next request starts a new one.
        Ok((404, _)) => true,
        // Most servers have nothing to say here.
        Ok(_) => false,
        Err(_) => true,
    }
}

impl McpClient {
    /// The request that keeps a stream open for news, in the version without a handshake.
    pub(super) fn subscription(&self) -> serde_json::Value {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut params = json!({
            "notifications": { "toolsListChanged": true, "promptsListChanged": true },
        });
        self.describe(&mut params);
        json!({ "jsonrpc": "2.0", "id": id, "method": "subscriptions/listen", "params": params })
    }
}
