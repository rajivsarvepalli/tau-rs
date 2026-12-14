//! Saying what a mistyped name was meant to be.
//!
//! A typo is answered better with the thing it resembled than with the whole list of what it could
//! have been: `tau -m anthropic/claudio-sonnet-4-5` used to print sixty-odd model names at the one
//! person who had already made a mistake. The same shape serves a slash command typed from memory.
//!
//! Two rules, because the two lists are different shapes:
//!
//! - [`nearest`] allows a name that *contains* what was typed, or is contained by it. That is what
//!   makes `sonnet` answer with the `claude-sonnet-*` family and `gpt-4o` answer with `gpt-4o-mini`,
//!   and it is safe because a catalog's names are long and specific.
//! - [`closest`] allows edit distance alone. Among the short words a person types at a prompt,
//!   containment is a trap: `/me` is contained in `/memory`, and answering a sentence that began
//!   `/me` with a command suggestion is worse than sending it to the model.

/// How many single-character edits apart two lowercase names are, capped at `stop`: nothing above
/// the bound anyone is comparing to is worth counting exactly, and a model list is long enough to
/// do the arithmetic on without a full matrix per pair.
pub(crate) fn edits(a: &str, b: &str) -> usize {
    let (left, right): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if left.is_empty() {
        return right.len();
    }
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];
    for (i, x) in left.iter().enumerate() {
        current[0] = i + 1;
        for (j, y) in right.iter().enumerate() {
            let cost = usize::from(x != y);
            current[j + 1] = (previous[j] + cost).min(previous[j + 1] + 1).min(current[j] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

/// How far a name may be from what was typed and still be worth offering. A bound rather than a
/// score: below one edit for a short word nothing is worth saying, and above a third of the length
/// the "suggestion" is a guess wearing a question mark.
fn bound(wanted: &str) -> usize {
    wanted.chars().count() / 3 + 1
}

/// The `limit` names closest to `wanted`, nearest first, ties broken by the name so the output is
/// stable. A name that contains `wanted`, or is contained by it, counts as close — see the module
/// note for why that is right for a model catalog and wrong for a command list.
pub(crate) fn nearest<'a>(wanted: &str, names: &'a [String], limit: usize) -> Vec<&'a str> {
    let wanted = wanted.to_lowercase();
    if wanted.is_empty() {
        return Vec::new();
    }
    let bound = bound(&wanted);
    let mut scored: Vec<(usize, &'a str)> = names
        .iter()
        .filter_map(|name| {
            let lower = name.to_lowercase();
            let distance = edits(&wanted, &lower);
            let close = distance <= bound || lower.contains(&wanted) || wanted.contains(&lower);
            close.then_some((distance, name.as_str()))
        })
        .collect();
    scored.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));
    scored.truncate(limit);
    scored.into_iter().map(|(_, name)| name).collect()
}

/// The `limit` words closest to `wanted` by edit distance alone, nearest first, ties broken by
/// the name. See the module note for why this does not take the containment shortcut the private
/// `nearest` does: among short words, containment answers `/me` with `/memory`.
pub fn closest<'a>(wanted: &str, names: &[&'a str], limit: usize) -> Vec<&'a str> {
    let wanted = wanted.to_lowercase();
    if wanted.is_empty() {
        return Vec::new();
    }
    let bound = bound(&wanted);
    let mut scored: Vec<(usize, &str)> = names
        .iter()
        .filter_map(|name| {
            let distance = edits(&wanted, &name.to_lowercase());
            (distance <= bound).then_some((distance, *name))
        })
        .collect();
    scored.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));
    scored.truncate(limit);
    scored.into_iter().map(|(_, name)| name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn the_bound_grows_with_the_word_and_is_one_below_a_third() {
        assert_eq!(edits("kitten", "sitting"), 3);
        assert_eq!(edits("", "abc"), 3);
        assert_eq!(edits("same", "same"), 0);
        // Characters, not bytes: `é` against `e` plus a combining acute is two edits.
        assert_eq!(edits("é", "e\u{301}"), 2);
        assert_eq!(bound("ab"), 1);
        assert_eq!(bound("help"), 2);
        assert_eq!(bound("resorces"), 3);
    }

    #[test]
    fn a_stem_counts_for_a_catalog_name_and_not_for_a_command() {
        // The catalog reading: `sonnet` is what someone typing it means, although it is three
        // characters from `claude-sonnet-4-5`'s front.
        let models = names(&["claude-sonnet-4-5", "claude-sonnet-4-6", "claude-2.1"]);
        assert_eq!(nearest("sonnet", &models, 3), ["claude-sonnet-4-5", "claude-sonnet-4-6"]);
        // The command reading: a word merely *inside* a command is not that command. `/me` is a
        // sentence's first word, not an abbreviation of `/memory`.
        let commands = ["memory", "model", "help"];
        assert!(closest("me", &commands, 3).is_empty(), "containment would have answered this with /memory");
        assert_eq!(closest("resorces", &commands, 3), Vec::<&str>::new(), "and /memory is not what this was");
    }

    #[test]
    fn a_typo_of_a_command_is_answered_and_a_far_word_is_not() {
        let commands = ["help", "quit", "retry", "reset", "resources", "reload", "rename", "resume", "find", "copy"];
        assert_eq!(closest("hlep", &commands, 3), ["help"], "two transpositions is one edit each");
        assert_eq!(closest("resorces", &commands, 3), ["resources"], "a dropped letter");
        assert_eq!(closest("rest", &commands, 3), ["reset"], "the nearer of two that both start the same");
        assert!(closest("zebra", &commands, 3).is_empty(), "nothing is better than a wrong guess");
        assert!(closest("", &commands, 3).is_empty());
    }

    #[test]
    fn a_tie_is_broken_by_the_name_so_the_answer_does_not_move() {
        let commands = ["resume", "reset"];
        // `rese` is two edits from both, in the order the list happens to be in. The answer is the
        // same either way round, because ties go to the name and not to the input order.
        assert_eq!(closest("rese", &commands, 3), ["reset", "resume"]);
        let shuffled = ["reset", "resume"];
        assert_eq!(closest("rese", &shuffled, 3), closest("rese", &commands, 3));
    }
}
