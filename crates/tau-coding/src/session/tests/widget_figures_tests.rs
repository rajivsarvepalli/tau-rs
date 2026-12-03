#![allow(clippy::unwrap_used)]

use super::*;
use crate::extensions::{Extension, Widget, WidgetView};
use crate::testing::ScriptedSession;

/// A widget that repeats what it was handed, so the test can compare it against the session's
/// own figures rather than against a number invented twice.
struct Echo;

impl Extension for Echo {
    fn name(&self) -> &str {
        "echo"
    }

    fn register(&self, api: &mut crate::extensions::ExtensionApi<'_>) {
        struct EchoWidget;
        impl Widget for EchoWidget {
            fn render(&self, view: &WidgetView) -> Option<String> {
                Some(format!("{}|{}|{}", view.turn_count, view.input_tokens, view.output_tokens))
            }
        }
        api.register_widget(EchoWidget);
    }
}

#[tokio::test]
async fn a_widget_is_shown_the_same_numbers_the_session_reports() {
    // Two sources of one truth is the bug: `budget` keeps its own tally because it has to react
    // mid-turn, but a widget draws what `/session` says, and if the two disagreed the person
    // would see one number in the sidebar and another above the input.
    let scripted = ScriptedSession::open(vec![FakeTurn::text("first"), FakeTurn::text("second")], vec![Arc::new(Echo)]).await.unwrap();
    scripted.ask("one").await.unwrap();
    scripted.ask("two").await.unwrap();

    let session = &scripted.session;
    let stats = session.stats();
    let drawn = session.draw_opinions().widget_lines(&session.widget_view());
    let expected = format!("{}|{}|{}", stats.turn_count, stats.input_tokens, stats.output_tokens);
    assert_eq!(drawn.as_slice(), [expected.as_str()], "the widget was handed figures that are not the session's: drew {drawn:?}, stats say {expected}");
    assert!(stats.turn_count >= 2, "the scripted run did not record two turns: {stats:?}");
}

#[tokio::test]
async fn an_unpriced_model_reaches_a_widget_as_no_number_at_all() {
    // `fake` has no price list, so a total would be a lie. The shape of the field is the whole
    // argument: a widget cannot read this as zero without going out of its way.
    let scripted = ScriptedSession::open(vec![FakeTurn::text("answer")], vec![Arc::new(Echo)]).await.unwrap();
    scripted.ask("one").await.unwrap();
    let session = &scripted.session;
    assert!(session.stats().estimated_cost.is_none(), "the fixture suddenly has prices, and this test's point is gone");
    let view = session.widget_view();
    assert_eq!(view.estimated_cost, None, "the view filled in a cost the session could not compute");
}
