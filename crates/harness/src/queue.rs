use std::collections::VecDeque;

use proto_common::{sender, ContentBlock, Sender};
use tokio::sync::{Mutex, Notify};

use crate::message_source::InboundMessage;

#[derive(Default)]
pub(crate) struct MessageQueue {
    items: Mutex<VecDeque<InboundMessage>>,
    ready: Notify,
}

impl MessageQueue {
    pub(crate) async fn push(&self, message: InboundMessage) {
        self.items.lock().await.push_back(message);
        self.ready.notify_one();
    }

    pub(crate) async fn wait_ready(&self) {
        while self.items.lock().await.is_empty() {
            self.ready.notified().await;
        }
    }

    pub(crate) async fn pop(&self) -> Option<InboundMessage> {
        self.items.lock().await.pop_front()
    }

    pub(crate) async fn take_back(&self, subject: &str) -> Option<Vec<ContentBlock>> {
        let mut items = self.items.lock().await;
        let idx = items.iter().rposition(
            |m| matches!(&m.sender.from, Some(sender::From::Person(p)) if p == subject),
        )?;
        items.remove(idx).map(|m| m.content)
    }
}

#[derive(Clone, Default)]
pub(crate) struct Inbox(std::sync::Arc<std::sync::Mutex<Vec<(Sender, String)>>>);

impl Inbox {
    pub(crate) fn push(&self, sender: Sender, message: String) {
        self.0.lock().unwrap().push((sender, message));
    }

    pub(crate) fn drain(&self) -> Vec<(Sender, String)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto_common::{content_text, text_content};

    use crate::test_doubles::{ALICE, BOB};

    fn item(sender: &str, text: &str) -> InboundMessage {
        InboundMessage {
            sender: Sender::person(sender),
            content: text_content(text),
            reply_channel_stream: None,
            message_id: format!("mid-{text}"),
        }
    }

    fn taken(content: Option<Vec<ContentBlock>>) -> Option<String> {
        content.map(|c| content_text(&c))
    }

    #[tokio::test]
    async fn take_back_only_removes_the_callers_newest_queued_message() {
        let queue = MessageQueue::default();
        queue.push(item(ALICE, "A0")).await;
        let running = queue.pop().await.unwrap();
        assert_eq!(content_text(&running.content), "A0");

        queue.push(item(ALICE, "A1")).await;
        queue.push(item(BOB, "B1")).await;
        queue.push(item(ALICE, "A2")).await;

        assert_eq!(
            taken(queue.take_back(ALICE).await).as_deref(),
            Some("A2"),
            "the first take-back removes alice's newest queued message"
        );
        assert_eq!(
            taken(queue.take_back(ALICE).await).as_deref(),
            Some("A1"),
            "the next take-back removes her next newest"
        );
        assert_eq!(
            taken(queue.take_back(ALICE).await),
            None,
            "bob's message and the running turn's message are not alice's to take back"
        );

        let next = queue.pop().await.unwrap();
        assert_eq!(next.sender, Sender::person(BOB));
        assert_eq!(
            content_text(&next.content),
            "B1",
            "bob's message is still queued"
        );
    }

    #[tokio::test]
    async fn take_back_matches_the_senders_subject_and_never_its_display_name() {
        let queue = MessageQueue::default();
        queue
            .push(InboundMessage {
                sender: Sender::named_person(ALICE, BOB),
                ..item(ALICE, "A1")
            })
            .await;

        assert_eq!(
            taken(queue.take_back(BOB).await),
            None,
            "a display name equal to bob's subject does not make the message bob's"
        );
        assert_eq!(
            taken(queue.take_back(ALICE).await).as_deref(),
            Some("A1"),
            "alice takes back her own named message by her subject"
        );
    }
}
