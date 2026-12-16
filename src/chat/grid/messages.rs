//! A turn's recent sends, independent of terminal size and pane history.
use super::{HISTORY, Theme, brief, pad, paint, pair, stamp, tint, wrap};
use serde_json::Value;
use std::{collections::VecDeque, time::Duration};
use unicode_width::UnicodeWidthStr;

pub(super) struct Message {
    to: Vec<usize>,
    text: String,
}

impl Message {
    pub(super) fn new(args: &Value) -> Self {
        let mut to: Vec<usize> = args["receivers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str()?.strip_prefix("peer_")?.parse().ok())
            .collect();
        to.sort_unstable();
        to.dedup();
        Self {
            to,
            text: brief(args["text"].as_str().unwrap_or("")),
        }
    }
}

#[derive(Default)]
pub(super) struct Feed {
    sent: usize,
    recent: VecDeque<(Duration, usize, Message)>,
}

impl Feed {
    pub(super) fn push(&mut self, at: Duration, sender: usize, message: Message) {
        if self.recent.len() == HISTORY {
            self.recent.pop_front();
        }
        self.sent += 1;
        self.recent.push_back((at, sender, message));
    }

    pub(super) fn lines(&self, width: usize, height: usize, color: Theme) -> Vec<String> {
        let title = pair("Message board", &format!("{} sent", self.sent), width);
        let mut rows = vec![
            paint(&title, "39", true, color),
            paint(&"─".repeat(width), "39", false, color),
        ];
        if self.recent.is_empty() {
            rows.push(paint(
                &pad("Waiting for messages", width),
                "39",
                false,
                color,
            ));
        }
        // Fit whole cards, newest at the bottom. Long messages show their opening.
        let mut cards = VecDeque::new();
        let mut left = height - rows.len();
        for (at, sender, message) in self.recent.iter().rev() {
            let Some(&first) = message.to.first() else {
                continue;
            };
            let mut body = wrap(&message.text, width - 3);
            if body.len() > 3 {
                body.truncate(3);
                body[2] = format!("{}…", body[2].trim_end());
            }
            let gap = usize::from(!cards.is_empty());
            let size = 1 + body.len() + gap;
            if size > left {
                break;
            }
            left -= size;
            let from = format!("peer_{sender}");
            let mut to = format!("peer_{first}");
            if message.to.len() > 1 {
                to.push_str(&format!(" +{}", message.to.len() - 1));
            }
            let bar = paint("▎", tint(first), true, color);
            let time = stamp(*at);
            let space = width.saturating_sub(5 + from.width() + to.width() + time.width());
            let header = format!(
                "{bar} {} → {}{}{}",
                paint(&from, tint(*sender), true, color),
                paint(&to, tint(first), true, color),
                " ".repeat(space),
                paint(&time, "39", false, color)
            );
            let mut card = vec![header];
            for line in body {
                card.push(format!("{bar}  {}", pad(&line, width - 3)));
            }
            if gap > 0 {
                card.push(" ".repeat(width));
            }
            cards.push_front(card);
        }
        rows.extend(cards.into_iter().flatten());
        rows.resize(height, " ".repeat(width));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Activity, Board, Theme, printable};
    use serde_json::json;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn only_successful_sends_appear_and_survive_resizing() {
        let mut board = Board::new("Test", 4);
        board.color = Theme::Plain;
        for (id, text) in [(1, "Verify the launch date.\u{1b}[2J"), (2, "Rejected")] {
            board.observe(
                "peer_0",
                Activity::ToolStarted {
                    id,
                    name: "send_message",
                    args: &json!({"receivers":["peer_1", "peer_2"], "text":text}),
                },
            );
        }
        for id in [2, 1] {
            board.observe(
                "peer_0",
                Activity::ToolEnded {
                    id,
                    failed: id == 2,
                    hits: None,
                    summary: None,
                },
            );
        }
        assert!(!board.rows((90, 24)).join("").contains("Message board"));
        let rows = board.rows((140, 24));
        assert!(
            rows.iter()
                .all(|row| row.width() == 139 && row.chars().all(printable))
        );
        let side = board.messages.lines(40, 20, Theme::Plain).join("\n");
        assert!(side.contains("1 sent") && side.contains("peer_0 → peer_1 +1"));
        assert!(side.contains("Verify the launch date.") && !side.contains("Rejected"));
    }
}
