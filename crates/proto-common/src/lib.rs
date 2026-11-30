pub mod sycophant {
    pub mod common {
        pub mod v1 {
            tonic::include_proto!("sycophant.common.v1");
        }
    }
}

pub use sycophant::common::v1::*;

impl Sender {
    pub fn person(subject: impl Into<String>) -> Self {
        Self {
            from: Some(sender::From::Person(subject.into())),
            display_name: None,
        }
    }

    pub fn named_person(subject: impl Into<String>, name: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            display_name: (!name.is_empty()).then_some(name),
            ..Self::person(subject)
        }
    }

    pub fn sub_agent(path: impl Into<String>) -> Self {
        Self {
            from: Some(sender::From::SubAgent(path.into())),
            display_name: None,
        }
    }

    pub fn parent_agent(agent: impl Into<String>) -> Self {
        Self {
            from: Some(sender::From::ParentAgent(agent.into())),
            display_name: None,
        }
    }

    pub fn sycophant() -> Self {
        Self {
            from: Some(sender::From::Sycophant(true)),
            display_name: None,
        }
    }
}

pub fn text_block(text: String) -> ContentBlock {
    ContentBlock {
        block: Some(content_block::Block::Text(TextBlock { text })),
    }
}

pub fn image_block(media_type: String, data: Vec<u8>) -> ContentBlock {
    ContentBlock {
        block: Some(content_block::Block::Image(ImageBlock { media_type, data })),
    }
}

pub fn file_block(filename: String, mime_type: String, size: u64) -> ContentBlock {
    ContentBlock {
        block: Some(content_block::Block::File(FileBlock {
            filename,
            mime_type,
            size,
        })),
    }
}

pub fn text_content(s: &str) -> Vec<ContentBlock> {
    vec![text_block(s.to_string())]
}

pub fn content_text(parts: &[ContentBlock]) -> String {
    parts
        .iter()
        .filter_map(|b| match b.block.as_ref() {
            Some(content_block::Block::Text(t)) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_text_skips_non_text_blocks() {
        let blocks = vec![
            text_block("a".to_string()),
            image_block("image/png".to_string(), vec![1, 2, 3]),
            file_block("f.txt".to_string(), "text/plain".to_string(), 3),
            text_block("b".to_string()),
        ];
        assert_eq!(content_text(&blocks), "a\nb");
    }

    #[test]
    fn message_with_file_block_serializes_and_round_trips() {
        let msg = Message {
            role: "user".into(),
            content: vec![
                text_block("see attached".into()),
                file_block("photo.png".into(), "image/png".into(), 1024),
            ],
            tool_calls: vec![],
            tool_call_id: None,
            is_error: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        let back: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(back.role, "user");
        assert_eq!(back.content.len(), 2);
        match back.content[1].block.as_ref().unwrap() {
            content_block::Block::File(f) => {
                assert_eq!(f.filename, "photo.png");
                assert_eq!(f.mime_type, "image/png");
                assert_eq!(f.size, 1024);
            }
            other => panic!("expected FileBlock, got {other:?}"),
        }
    }

    #[test]
    fn a_sender_saved_without_a_display_name_loads_as_the_unnamed_person() {
        let mut saved = serde_json::to_value(Sender::named_person("alice", "Alice")).unwrap();
        saved.as_object_mut().unwrap().remove("display_name");
        let back: Sender = serde_json::from_value(saved).unwrap();
        assert_eq!(back, Sender::person("alice"));
    }
}
