//! Keys that no binding claimed, offered to extensions in installation order.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::extensions::{Extension, KeyAction, KeyEventView};

fn key(name: &'static str) -> KeyEventView {
    KeyEventView { key: name.to_owned(), character: name.chars().next().filter(|_| !name.contains('+')), control: false, alt: false, shift: false }
}

/// An extension that takes one key, and counts how often it was asked.
struct Taker {
    name: &'static str,
    takes: &'static str,
    asked: Arc<AtomicUsize>,
}

impl Extension for Taker {
    fn name(&self) -> &str {
        self.name
    }

    fn on_key(&self, key: &KeyEventView) -> KeyAction {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if key.key == self.takes { KeyAction::Consume } else { KeyAction::Pass }
    }
}

struct Breaks;

impl Extension for Breaks {
    fn name(&self) -> &str {
        "breaks"
    }

    fn on_key(&self, _key: &KeyEventView) -> KeyAction {
        panic!("a key hook that falls over");
    }
}

async fn session_with(extensions: Vec<Arc<dyn Extension>>) -> CodingSession {
    let fixture = fixture([FakeTurn::text("ok")]).with_extensions(extensions);
    fixture.open().await
}

#[tokio::test]
async fn the_first_extension_to_take_a_key_wins_and_the_rest_are_not_asked() {
    let asked = Arc::new(AtomicUsize::new(0));
    let second = Arc::new(AtomicUsize::new(0));
    let session = session_with(vec![
        Arc::new(Taker { name: "first", takes: "f2", asked: Arc::clone(&asked) }),
        Arc::new(Taker { name: "second", takes: "f2", asked: Arc::clone(&second) }),
    ])
    .await;

    assert_eq!(session.key_to_extensions(&key("f2")), KeyAction::Consume);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(second.load(Ordering::SeqCst), 0, "the key went past an extension that had taken it");

    // A key nobody takes reaches all of them, and comes back as not taken.
    assert_eq!(session.key_to_extensions(&key("f3")), KeyAction::Pass);
    assert_eq!(second.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_panicking_extension_does_not_take_the_key_and_the_one_behind_it_still_can() {
    // The failure must not be able to eat input: a broken extension that "took" every key would
    // freeze the editor in a way the person cannot connect to the thing they installed.
    let asked = Arc::new(AtomicUsize::new(0));
    let session = session_with(vec![Arc::new(Breaks), Arc::new(Taker { name: "after", takes: "f2", asked: Arc::clone(&asked) })]).await;

    assert_eq!(session.key_to_extensions(&key("f2")), KeyAction::Consume, "the panic stopped the next extension from being asked");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    // And the pass-through case: with only the broken one, the key is simply not taken.
    let only_broken = session_with(vec![Arc::new(Breaks)]).await;
    assert_eq!(only_broken.key_to_extensions(&key("f2")), KeyAction::Pass);
}

#[tokio::test]
async fn an_extension_with_no_opinion_is_handed_the_key_before_the_editor() {
    // The default hook: an extension that never mentions keys still lets them through, so the hook
    // cannot be a reason to wrap an extension in key handling it does not want.
    struct Plain;
    impl Extension for Plain {
        fn name(&self) -> &str {
            "plain"
        }
    }
    let session = session_with(vec![Arc::new(Plain)]).await;
    assert_eq!(session.key_to_extensions(&key("a")), KeyAction::Pass);
}
