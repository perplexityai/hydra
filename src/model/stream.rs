//! Assemble Chat Completions SSE into the normal completion envelope. Previews
//! are for the terminal only. Never dispatch a fragment, even a valid JSON one.
use crate::{UpstreamFailure, protocol::InvalidModelOutput};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug)]
pub enum Preview<'a> {
    Thinking(&'a str),
    Text(&'a str),
    Arguments {
        index: u64,
        name: &'a str,
        arguments: &'a str,
    },
}

#[derive(Default)]
pub(super) struct Decoder {
    line: Vec<u8>,
    data: Vec<u8>,
    message: Value,
    calls: BTreeMap<u64, Value>,
    details: BTreeMap<u64, Value>,
    finish_reason: Value,
    usage: Value,
    done: bool,
}

fn append(dst: &mut Value, value: &Value) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    let s = value.as_str().context(InvalidModelOutput)?;
    match dst {
        Value::String(text) => text.push_str(s),
        Value::Null => *dst = value.clone(),
        _ => return Err(InvalidModelOutput.into()),
    }
    Ok(())
}

impl Decoder {
    // Network chunks may split a Unicode scalar, JSON field, or CRLF pair.
    pub(super) fn push(
        &mut self,
        bytes: &[u8],
        preview: &mut impl FnMut(Preview<'_>),
    ) -> Result<bool> {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            self.line.extend_from_slice(part);
            if !part.ends_with(b"\n") {
                continue;
            }
            self.line.pop();
            if self.line.last() == Some(&b'\r') {
                self.line.pop();
            }
            if self.line.is_empty() && !self.data.is_empty() {
                if self.data.trim_ascii() == b"[DONE]" {
                    self.done = true;
                    return Ok(true);
                }
                let chunk: Value = serde_json::from_slice(&self.data)
                    .context(UpstreamFailure("invalid stream event"))?;
                self.data.clear();
                self.merge(chunk, preview)?;
            } else if let Some(data) = self.line.strip_prefix(b"data:") {
                self.data.extend_from_slice(data);
                self.data.push(b'\n');
            }
            self.line.clear();
        }
        Ok(false)
    }

    fn merge(&mut self, mut chunk: Value, preview: &mut impl FnMut(Preview<'_>)) -> Result<()> {
        ensure!(
            chunk.is_object() && chunk["error"].is_null(),
            UpstreamFailure("inference stream returned an error")
        );
        if !chunk["usage"].is_null() {
            self.usage = chunk["usage"].take();
        }
        let choices = chunk["choices"].as_array().context(InvalidModelOutput)?;
        if choices.is_empty() {
            return Ok(());
        }
        ensure!(
            choices.len() == 1 && self.finish_reason.is_null(),
            InvalidModelOutput
        );
        let c = &choices[0];
        ensure!(c["index"].is_null() || c["index"] == 0, InvalidModelOutput);
        let d = &c["delta"];
        ensure!(
            d.is_object() && (d["role"].is_null() || d["role"] == "assistant"),
            InvalidModelOutput
        );
        if self.message.is_null() {
            self.message = json!({"role":"assistant","content":null});
        }
        for key in ["reasoning_content", "reasoning", "content"] {
            if !d[key].is_null() {
                append(&mut self.message[key], &d[key])?;
            }
        }
        let thinking = d["reasoning_content"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| d["reasoning"].as_str())
            .unwrap_or("");
        if !thinking.is_empty() {
            preview(Preview::Thinking(thinking));
        }
        if !d["reasoning_details"].is_null() {
            for (pos, block) in d["reasoning_details"]
                .as_array()
                .context(InvalidModelOutput)?
                .iter()
                .enumerate()
            {
                let index = block["index"].as_u64().unwrap_or(pos as u64);
                let dst = self.details.entry(index).or_insert_with(|| json!({}));
                for (key, value) in block.as_object().context(InvalidModelOutput)? {
                    if matches!(key.as_str(), "text" | "summary" | "data" | "signature") {
                        append(&mut dst[key], value)?;
                    } else if !value.is_null() {
                        dst[key] = value.clone();
                    }
                }
                // Only provider-visible text; never render signatures or encrypted payloads.
                if thinking.is_empty() {
                    let text = match dst["type"].as_str() {
                        Some("reasoning.summary") => block["summary"].as_str(),
                        Some("reasoning.text") => block["text"].as_str(),
                        _ => None,
                    };
                    if let Some(text) = text.filter(|s| !s.is_empty()) {
                        preview(Preview::Thinking(text));
                    }
                }
            }
        }
        if let Some(text) = d["content"].as_str().filter(|s| !s.is_empty()) {
            preview(Preview::Text(text));
        }
        if !d["tool_calls"].is_null() {
            for part in d["tool_calls"].as_array().context(InvalidModelOutput)? {
                let index = part["index"].as_u64().context(InvalidModelOutput)?;
                let call = self
                    .calls
                    .entry(index)
                    .or_insert_with(|| json!({"function":{}}));
                for key in ["type", "id"] {
                    if !part[key].is_null() {
                        ensure!(
                            call[key].is_null() || call[key] == part[key],
                            InvalidModelOutput
                        );
                        call[key] = part[key].clone();
                    }
                }
                let f = &part["function"];
                for key in ["name", "arguments"] {
                    append(&mut call["function"][key], &f[key])?;
                }
                preview(Preview::Arguments {
                    index,
                    name: call["function"]["name"].as_str().unwrap_or(""),
                    arguments: call["function"]["arguments"].as_str().unwrap_or(""),
                });
            }
        }
        self.finish_reason = c["finish_reason"].clone();
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<Value> {
        ensure!(
            self.done && !self.finish_reason.is_null(),
            UpstreamFailure("incomplete inference stream; no tools dispatched")
        );
        if !self.calls.is_empty() {
            ensure!(
                self.calls.keys().copied().eq(0..self.calls.len() as u64),
                InvalidModelOutput
            );
            self.message["tool_calls"] = Value::Array(self.calls.into_values().collect());
        }
        if !self.details.is_empty() {
            self.message["reasoning_details"] = Value::Array(self.details.into_values().collect());
        }
        Ok(
            json!({"choices":[{"message":self.message,"finish_reason":self.finish_reason}],"usage":self.usage}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::decode, protocol::Usage};

    fn frame(delta: Value, finish: Option<&str>) -> String {
        let value = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        format!("data: {value}\r\n\r\n")
    }

    #[test]
    fn fragmented_unicode_and_reasoning_are_preserved_without_leaking_opaque_blocks() {
        let wire = [
            ": ping\r\n\r\n".to_owned(),
            frame(json!({"role":"assistant", "reasoning_content":"对", "reasoning_details":[
                {"index":0,"type":"reasoning.text","text":"对","signature":"sig"},
                {"index":1,"type":"reasoning.encrypted","data":"opaque","text":"not visible"}
            ]}),None),
            frame(json!({"reasoning_details":[
                {"index":0,"type":"reasoning.text","text":"比","signature":"ned"},
                {"index":1,"type":"reasoning.encrypted","data":"123"},
                {"index":2,"type":"reasoning.summary","summary":"…"}
            ]}),None),
            frame(json!({"content":"你好"}),None),
            frame(json!({"content":"!"}),Some("stop")),
            "data: {\"choices\":[],\r\ndata: \"usage\":{\"prompt_tokens\":8,\"completion_tokens\":5}}\r\n\r\ndata: [DONE]\r\n\r\n".to_string(),
        ].concat();
        for size in [1, 2, 7, 29, wire.len()] {
            let mut decoder = Decoder::default();
            let (mut thinking, mut text) = (String::new(), String::new());
            for bytes in wire.as_bytes().chunks(size) {
                decoder
                    .push(bytes, &mut |p| match p {
                        Preview::Thinking(s) => thinking.push_str(s),
                        Preview::Text(s) => text.push_str(s),
                        _ => panic!("unexpected tool"),
                    })
                    .unwrap();
            }
            let raw = decoder.finish().unwrap();
            assert_eq!(thinking, "对比…");
            assert_eq!(text, "你好!");
            assert_eq!(raw["usage"]["completion_tokens"], 5);
            let message = decode(raw, Usage::default()).unwrap().message;
            assert_eq!(message.text(), text);
            let details = message.reasoning_details.unwrap();
            assert_eq!(details[0]["text"], "对比");
            assert_eq!(details[0]["signature"], "signed");
            assert_eq!(details[1]["data"], "opaque123");
        }
    }

    #[test]
    fn interleaved_tools_are_assembled_by_index_not_arrival_order() {
        let mut decoder = Decoder::default();
        let mut seen = vec![];
        let frames = [
            frame(
                json!({"tool_calls":[
                    {"index":1,"id":"b","type":"function","function":{"name":"read","arguments":"{\"file_"}},
                    {"index":0,"id":"a","type":"function","function":{"name":"ba","arguments":"{\"command\":"}}
                ]}),
                None,
            ),
            frame(
                json!({"tool_calls":[
                    {"index":0,"function":{"name":"sh","arguments":"\"pwd\"}"}},
                    {"index":1,"function":{"arguments":"path\":\"x\"}"}}
                ]}),
                Some("tool_calls"),
            ),
            "data: [DONE]\n\n".to_owned(),
        ];
        for bytes in frames.concat().as_bytes().chunks(3) {
            decoder
                .push(bytes, &mut |p| {
                    if let Preview::Arguments {
                        index,
                        name,
                        arguments,
                    } = p
                    {
                        seen.push((index, name.to_owned(), arguments.to_owned()));
                    }
                })
                .unwrap();
        }
        assert_eq!(seen.len(), 4);
        assert_eq!(seen[2], (0, "bash".into(), r#"{"command":"pwd"}"#.into()));
        let calls = decode(decoder.finish().unwrap(), Usage::default())
            .unwrap()
            .message
            .tool_calls;
        assert_eq!(calls[0].id, "a");
        assert_eq!(calls[1].function.arguments, r#"{"file_path":"x"}"#);
    }

    #[test]
    fn no_partial_batch_on_disconnect_bad_index_or_malformed_arguments() {
        let first = json!({"index":0,"id":"a","type":"function","function":{"name":"write","arguments":"{}"}});
        let done = "data: [DONE]\n\n";
        let valid = frame(json!({"tool_calls":[first]}), Some("tool_calls"));
        let missing_index = json!({"index":2,"id":"b","type":"function","function":{"name":"read","arguments":"{}"}});
        let bad_args = json!({"index":1,"id":"b","type":"function","function":{"name":"read","arguments":"{"}});
        for input in [
            valid.clone(),
            format!("{valid}data: [DONE]"),
            format!("{valid}data: {{\"error\":{{}}}}\n\n{done}"),
            format!("{valid}data: not-json\n\n{done}"),
            frame(json!({"tool_calls":[first]}), None) + done,
            frame(
                json!({"tool_calls":[first,missing_index]}),
                Some("tool_calls"),
            ) + done,
            frame(json!({"tool_calls":[first,bad_args]}), Some("tool_calls")) + done,
        ] {
            let mut decoder = Decoder::default();
            let result = decoder
                .push(input.as_bytes(), &mut |_| {})
                .and_then(|_| decoder.finish())
                .and_then(|raw| decode(raw, Usage::default()));
            assert!(result.is_err(), "{input}");
        }
    }
}
