use crusty_core::wire::{escape_tag_value, unescape_tag_value, Message, Prefix, Tags};
use proptest::prelude::*;

fn tag_key_strategy() -> impl Strategy<Value = String> {
    prop::string::string_regex("[+]?[a-zA-Z0-9][a-zA-Z0-9./-]{0,15}").unwrap()
}

fn tag_val_strategy() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        Just(None),
        prop::string::string_regex("[^\\x00]{1,24}")
            .unwrap()
            .prop_map(Some),
    ]
}

fn command_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        prop::string::string_regex("[A-Z]{2,12}").unwrap(),
        prop::string::string_regex("[0-9]{3}").unwrap(),
    ]
}

fn middle_param_strategy() -> impl Strategy<Value = String> {
    prop::string::string_regex("[^\\x00\\r\\n :][^\\x00\\r\\n ]{0,15}").unwrap()
}

fn trailing_param_strategy() -> impl Strategy<Value = String> {
    prop::string::string_regex("[^\\x00\\r\\n]{0,48}").unwrap()
}

proptest! {
    #[test]
    fn parse_bytes_never_panics_on_arbitrary_input(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
        let _ = Message::parse_bytes(&bytes);
    }

    #[test]
    fn parse_str_never_panics_on_arbitrary_unicode(line in ".*") {
        let _ = Message::parse_str(&line);
    }

    #[test]
    fn tag_escape_unescape_roundtrip(val in "[^\\x00]{0,64}") {
        let escaped = escape_tag_value(&val);
        prop_assert!(!escaped.contains(';'));
        prop_assert!(!escaped.contains(' '));
        prop_assert!(!escaped.contains('\r'));
        prop_assert!(!escaped.contains('\n'));
        prop_assert_eq!(unescape_tag_value(&escaped), val);
    }

    #[test]
    fn message_wire_roundtrip(
        tag_entries in prop::collection::vec((tag_key_strategy(), tag_val_strategy()), 0..4),
        with_prefix in any::<bool>(),
        command in command_strategy(),
        middle in prop::collection::vec(middle_param_strategy(), 0..4),
        trailing in prop::option::of(trailing_param_strategy()),
    ) {
        let mut tags = Tags::new();
        for (k, v) in tag_entries {
            tags.insert(k, v);
        }

        let mut params = middle;
        if let Some(t) = trailing {
            params.push(t);
        }

        let mut msg = Message::new(command, params).with_tags(tags);
        if with_prefix {
            msg = msg.with_prefix(Prefix::User {
                nick: "alice".into(),
                user: Some("u".into()),
                host: Some("example.org".into()),
            });
        }

        let wire = msg.to_wire();
        prop_assert!(wire.ends_with("\r\n"));
        let reparsed = Message::parse_str(&wire).expect("serialized message must parse cleanly");
        prop_assert_eq!(reparsed, msg);
    }
}
