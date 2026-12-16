//! Direct peer messages, returned by `wait_messages` or delivered after the recipient's next tool results.

use super::Rejected;
use crate::Journal;
use anyhow::{Result, bail, ensure};
use hydra_code_mode_daemon::FunctionDefinition;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::watch;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub from: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
}

pub struct Inbox {
    /// Undelivered messages per peer; `None` once the peer has ended.
    pending: Mutex<HashMap<String, Option<Vec<Message>>>>,
    coordinator: String,
    arrived: watch::Sender<()>,
    journal: Arc<Journal>,
}

impl Inbox {
    pub fn new(journal: Arc<Journal>, roster: &[String]) -> Self {
        Self {
            pending: Mutex::new(
                roster
                    .iter()
                    .map(|peer| (peer.clone(), Some(Vec::new())))
                    .collect(),
            ),
            coordinator: roster[0].clone(),
            arrived: watch::channel(()).0,
            journal,
        }
    }

    pub fn send(&self, sender: &str, receivers: &[String], text: &str) -> Result<()> {
        ensure!(
            text.len() <= 16_384,
            Rejected("messages are limited to 16384 bytes".into())
        );
        ensure!(
            !receivers.is_empty(),
            Rejected("receivers must not be empty".into())
        );
        let mut receivers = receivers.to_vec();
        receivers.sort();
        receivers.dedup();
        let mut pending = self.pending.lock().unwrap();
        for receiver in &receivers {
            match pending.get(receiver) {
                _ if receiver == sender => bail!(Rejected("you cannot message yourself".into())),
                None => bail!(Rejected(format!("unknown peer {receiver}"))),
                Some(None) => bail!(Rejected(format!("{receiver} has ended"))),
                Some(Some(_)) => {}
            }
        }
        self.journal.record(
            "message.sent",
            json!({"sender":sender,"receivers":receivers,"text":text}),
        )?;
        let message = Message {
            from: sender.into(),
            kind: "message".into(),
            text: text.into(),
        };
        for receiver in &receivers {
            if let Some(Some(inbox)) = pending.get_mut(receiver) {
                inbox.push(message.clone());
            }
        }
        self.arrived.send_replace(());
        Ok(())
    }

    fn take(&self, peer: &str) -> Vec<Message> {
        let mut pending = self.pending.lock().unwrap();
        pending
            .get_mut(peer)
            .and_then(Option::as_mut)
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// Takes the messages waiting for `peer`, rendered for its next model input.
    pub fn deliver(&self, peer: &str) -> Vec<String> {
        let render = |m: Message| {
            format!(
                "<peer-message from=\"{}\" type=\"{}\">\n{}\n</peer-message>",
                m.from, m.kind, m.text
            )
        };
        self.take(peer).into_iter().map(render).collect()
    }

    /// Waits until messages arrive for `peer` and takes them; empty on timeout.
    async fn wait(&self, peer: &str, timeout: Duration) -> Vec<Message> {
        // Subscribe before inspecting the inbox so an arrival cannot be missed.
        let mut arrived = self.arrived.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let messages = self.take(peer);
            if !messages.is_empty()
                || tokio::time::timeout_at(deadline, arrived.changed())
                    .await
                    .is_err()
            {
                return messages;
            }
        }
    }

    /// Ends `peer`. Its final response goes to the coordinator, or from the coordinator to
    /// everyone still running.
    pub fn end(&self, peer: &str, final_response: Option<String>) {
        let mut pending = self.pending.lock().unwrap();
        pending.insert(peer.into(), None);
        let text = final_response
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| format!("{peer} stopped without a final response."));
        let receivers: Vec<_> = if peer == self.coordinator {
            pending.keys().cloned().collect()
        } else {
            vec![self.coordinator.clone()]
        };
        for receiver in receivers {
            if let Some(Some(inbox)) = pending.get_mut(&receiver) {
                inbox.push(Message {
                    from: peer.into(),
                    kind: "final-response".into(),
                    text: text.clone(),
                });
            }
        }
        self.arrived.send_replace(());
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendMessage {
    receivers: Vec<String>,
    text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sent {
    pub receivers: Vec<String>,
}

impl SendMessage {
    pub(crate) fn definition() -> FunctionDefinition {
        FunctionDefinition {
            name: "send_message".into(),
            description: concat!(
                "Send text to other peers. Each receiver sees it after its next tool results; ",
                "it does not interrupt their work. Maximum 16384 UTF-8 bytes. Fails if a receiver ",
                "is unknown, is you, or has ended.",
            )
            .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "receivers": {
                        "type": "array",
                        "items": {"type": "string"},
                        "minItems": 1,
                        "description": "Peer IDs, such as [\"peer_1\"]; list every other peer to message the whole team."
                    },
                    "text": {"type": "string"}
                },
                "required": ["receivers", "text"],
                "additionalProperties": false
            }),
            output_schema: Value::Null,
            deferred: false,
        }
    }

    pub(crate) fn call(self, inbox: &Inbox, peer: &str) -> Result<Sent> {
        inbox.send(peer, &self.receivers, &self.text)?;
        Ok(Sent {
            receivers: self.receivers,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WaitMessages {
    #[serde(default = "default_timeout")]
    timeout_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Waited {
    pub messages: Vec<Message>,
}

impl WaitMessages {
    pub(crate) fn definition() -> FunctionDefinition {
        FunctionDefinition {
            name: "wait_messages".into(),
            description: concat!(
                "Wait for messages from other peers, including final responses. Returns {messages}, ",
                "each {from, type, text}, as soon as any arrive, or an empty list after timeout_ms, so ",
                "prefer long timeouts (minutes) over repeated short waits. Messages also arrive after ",
                "your other tool results, so wait only when you have nothing else to do.",
            )
            .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "timeout_ms": {"type": "integer", "minimum": 10000, "maximum": 300000, "default": 30000, "description": "Shorter values are raised to 10000."}
                },
                "required": [],
                "additionalProperties": false
            }),
            output_schema: Value::Null,
            deferred: false,
        }
    }

    pub(crate) async fn call(self, inbox: &Inbox, peer: &str) -> Result<Waited> {
        ensure!(
            self.timeout_ms <= 300_000,
            Rejected("timeout_ms must be at most 300000".into())
        );
        let messages = inbox
            .wait(peer, Duration::from_millis(self.timeout_ms.max(10_000)))
            .await;
        Ok(Waited { messages })
    }
}

fn default_timeout() -> u64 {
    30_000
}
