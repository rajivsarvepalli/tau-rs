//! A list to choose from, with a filter typed above it.

/// One row of a picker.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PickerItem {
    pub label: String,
    /// Shown dimmed after the label.
    pub detail: String,
    /// What choosing the row means to whoever opened the picker.
    pub value: String,
    /// A mark in front of the row: the active model, a favorite, the current entry.
    pub marked: bool,
}

impl PickerItem {
    pub fn new(label: impl Into<String>, detail: impl Into<String>, value: impl Into<String>) -> Self {
        Self { label: label.into(), detail: detail.into(), value: value.into(), marked: false }
    }

    pub fn marked(mut self, marked: bool) -> Self {
        self.marked = marked;
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct Picker {
    pub title: String,
    /// A line of help under the list.
    pub hint: String,
    items: Vec<PickerItem>,
    filter: String,
    /// Indexes into `items` of the rows that match the filter.
    matches: Vec<usize>,
    /// The chosen row, as an index into `matches`.
    selected: usize,
    /// Whether typing is ignored instead of filtering the rows.
    fixed: bool,
}

/// Whether every word of the filter appears in the text. Case is ignored.
fn matches_filter(text: &str, filter: &str) -> bool {
    let text = text.to_lowercase();
    filter.split_whitespace().all(|word| text.contains(&word.to_lowercase()))
}

impl Picker {
    pub fn new(title: impl Into<String>, items: Vec<PickerItem>) -> Self {
        let mut picker = Self { title: title.into(), items, ..Self::default() };
        picker.refilter();
        // Start on the marked row: the current model, session or entry.
        picker.selected = picker.matches.iter().position(|index| picker.items[*index].marked).unwrap_or(0);
        picker
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }

    /// Refresh the choices without throwing away a search or moving off a row that remains.
    pub(crate) fn replace_items(&mut self, items: Vec<PickerItem>) {
        let selected = self.selected().map(|item| item.value.clone());
        self.items = items;
        self.refilter();
        self.selected = self
            .matches
            .iter()
            .position(|index| selected.as_ref() == Some(&self.items[*index].value))
            .or_else(|| self.matches.iter().position(|index| self.items[*index].marked))
            .unwrap_or(0);
    }

    /// Start on this row instead of the marked or the first one.
    pub fn starting_at(mut self, row: usize) -> Self {
        self.selected = row.min(self.matches.len().saturating_sub(1));
        self
    }

    /// Take no filter: typing changes nothing. For a short list where a stray key must not
    /// move the choice.
    pub fn without_filter(mut self) -> Self {
        self.fixed = true;
        self
    }

    /// Whether typing filters the rows.
    pub fn takes_filter(&self) -> bool {
        !self.fixed
    }

    fn refilter(&mut self) {
        let filter = self.filter.trim();
        self.matches =
            (0..self.items.len()).filter(|index| matches_filter(&format!("{} {}", self.items[*index].label, self.items[*index].detail), filter)).collect();
        self.selected = self.selected.min(self.matches.len().saturating_sub(1));
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    pub fn type_char(&mut self, ch: char) {
        if self.fixed {
            return;
        }
        self.filter.push(ch);
        self.selected = 0;
        self.refilter();
    }

    pub fn backspace(&mut self) {
        self.filter.pop();
        self.refilter();
    }

    pub fn move_by(&mut self, delta: isize) {
        if self.matches.is_empty() {
            return;
        }
        let last = self.matches.len() - 1;
        self.selected = self.selected.saturating_add_signed(delta).min(last);
    }

    pub fn selected(&self) -> Option<&PickerItem> {
        self.matches.get(self.selected).map(|index| &self.items[*index])
    }

    /// Flip the mark of the chosen row and return it: for lists where rows are toggled.
    pub fn toggle_selected(&mut self) -> Option<&PickerItem> {
        let index = *self.matches.get(self.selected)?;
        self.items[index].marked = !self.items[index].marked;
        Some(&self.items[index])
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The rows to draw in a list `height` rows tall, with whether each is the chosen one.
    pub fn visible(&self, height: usize) -> Vec<(&PickerItem, bool)> {
        let height = height.max(1);
        let first = self.selected.saturating_sub(height - 1).min(self.matches.len().saturating_sub(height));
        let first = if self.selected < first { self.selected } else { first };
        self.matches.iter().enumerate().skip(first).take(height).map(|(position, index)| (&self.items[*index], position == self.selected)).collect()
    }

    /// How many rows match, and how many there are.
    pub fn counts(&self) -> (usize, usize) {
        (self.matches.len(), self.items.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker() -> Picker {
        let items = vec![
            PickerItem::new("anthropic/claude-opus", "200k", "a"),
            PickerItem::new("anthropic/claude-sonnet", "200k", "b").marked(true),
            PickerItem::new("openai/gpt-5", "400k", "c"),
            PickerItem::new("openai/gpt-5-mini", "400k", "d"),
        ];
        Picker::new("Models", items)
    }

    #[test]
    fn the_marked_row_is_chosen_first_and_typing_filters() {
        let mut picker = picker();
        assert_eq!(picker.selected().unwrap().value, "b");
        for ch in "GPT mini".chars() {
            picker.type_char(ch);
        }
        assert_eq!(picker.counts(), (1, 4));
        assert_eq!(picker.selected().unwrap().value, "d");
        for _ in 0..5 {
            picker.backspace();
        }
        assert_eq!(picker.filter(), "GPT");
        assert_eq!(picker.counts(), (2, 4));
        picker.type_char('z');
        assert!(picker.selected().is_none());
        picker.move_by(1);
    }

    #[test]
    fn moving_stays_in_range_and_the_window_follows_the_choice() {
        let mut picker = picker();
        picker.move_by(-10);
        assert_eq!(picker.selected().unwrap().value, "a");
        picker.move_by(10);
        assert_eq!(picker.selected().unwrap().value, "d");
        let visible: Vec<(&str, bool)> = picker.visible(2).iter().map(|(item, chosen)| (item.value.as_str(), *chosen)).collect();
        assert_eq!(visible, [("c", false), ("d", true)]);
        picker.move_by(-3);
        let visible: Vec<&str> = picker.visible(2).iter().map(|(item, _)| item.value.as_str()).collect();
        assert_eq!(visible, ["a", "b"]);
        assert!(picker.toggle_selected().unwrap().marked);
    }

    #[test]
    fn a_list_can_start_on_a_given_row_and_ignore_typing() {
        let mut picker = picker().starting_at(3).without_filter();
        assert_eq!(picker.selected().unwrap().value, "d");
        for ch in "anthropic".chars() {
            picker.type_char(ch);
        }
        assert_eq!(picker.counts(), (4, 4));
        assert_eq!(picker.selected().unwrap().value, "d", "typing moved nothing");
        assert!(!picker.takes_filter());
        // A row that is not there is the last one.
        assert_eq!(super::Picker::new("Two", vec![PickerItem::new("a", "", "a"), PickerItem::new("b", "", "b")]).starting_at(9).selected().unwrap().value, "b");
    }
}
