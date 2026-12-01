//! Searchable actions; execution stays in App so shortcuts and the palette share behavior.

use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Padding, Paragraph};

use crate::manage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Key(char),
    Compact,
    Full,
    GroupRepo,
    GroupUser,
}

const ACTIONS: &[(&str, &str, Action)] = &[
    ("Open PR in browser", "o", Action::Key('o')),
    ("Preview selected PR", "p", Action::Key('p')),
    ("Use compact table", "", Action::Compact),
    ("Use full table", "", Action::Full),
    ("Reset all filters", "X", Action::Key('X')),
    ("Toggle failing CI filter", "f", Action::Key('f')),
    (
        "Toggle requested reviews filter (for you)",
        "w",
        Action::Key('w'),
    ),
    ("Toggle my PRs filter", "m", Action::Key('m')),
    ("Toggle new PRs filter", "u", Action::Key('u')),
    ("Toggle approved filter", "a", Action::Key('a')),
    ("Toggle needs review filter", "n", Action::Key('n')),
    ("Toggle hide drafts filter", "d", Action::Key('d')),
    ("Search PRs", "/", Action::Key('/')),
    ("Group by repository", "", Action::GroupRepo),
    ("Group by author", "", Action::GroupUser),
    ("Reload all sources", "r", Action::Key('r')),
    ("Retry failed sources", "R", Action::Key('R')),
    ("Manage sources (add, edit, delete)", "s", Action::Key('s')),
    ("View or request reviewers", "v", Action::Key('v')),
    ("Open CI checks in browser", "c", Action::Key('c')),
    ("Copy PR URL", "y", Action::Key('y')),
    ("Toggle PR seen / unread", "space", Action::Key(' ')),
    ("Toggle desktop notifications", "b", Action::Key('b')),
    ("Keyboard help", "?", Action::Key('?')),
    ("Quit", "q", Action::Key('q')),
];

#[derive(Default)]
pub struct Palette {
    query: String,
    cursor: usize,
    state: ListState,
}

pub enum Outcome {
    Keep,
    Close,
    Run(Action),
}

impl Palette {
    fn matches(&self) -> Vec<usize> {
        let words: Vec<_> = self
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        ACTIONS
            .iter()
            .enumerate()
            .filter_map(|(i, (label, _, _))| {
                let label = label.to_lowercase();
                words.iter().all(|word| label.contains(word)).then_some(i)
            })
            .collect()
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Outcome {
        let count = self.matches().len();
        match key.code {
            KeyCode::Esc => return Outcome::Close,
            KeyCode::Enter => {
                if let Some(i) = self.matches().get(self.cursor) {
                    return Outcome::Run(ACTIONS[*i].2);
                }
            }
            KeyCode::Down => self.cursor = (self.cursor + 1).min(count.saturating_sub(1)),
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = count.saturating_sub(1),
            KeyCode::Backspace => {
                self.query.pop();
                self.cursor = 0;
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.query.clear();
                self.cursor = 0;
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.query.push(c);
                self.cursor = 0;
            }
            _ => {}
        }
        Outcome::Keep
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect) {
        let matches = self.matches();
        let rect = manage::popup(area, 72, (matches.len().min(12) + 6) as u16);
        frame.render_widget(Clear, rect);
        let block = Block::bordered()
            .title(" Actions ".bold())
            .padding(Padding::horizontal(1));
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        let [input, body, help] = inner.layout(&Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(0),
            Constraint::Length(1),
        ]));
        frame.render_widget(Paragraph::new(format!(": {}█", self.query)), input);
        if matches.is_empty() {
            frame.render_widget(
                Paragraph::new("No matching actions. Backspace to change the search.").dim(),
                body,
            );
        } else {
            let items = matches.into_iter().map(|i| {
                let (label, key, _) = ACTIONS[i];
                ListItem::new(Line::from(vec![
                    Span::raw(label),
                    Span::styled(format!("  {key}"), Style::new().dim()),
                ]))
            });
            self.state.select(Some(self.cursor));
            frame.render_stateful_widget(
                List::new(items)
                    .highlight_style(Style::new().reversed())
                    .highlight_symbol("› "),
                body,
                &mut self.state,
            );
        }
        frame.render_widget(
            manage::keys(&[("↑↓", "Choose"), ("enter", "Run"), ("esc", "Close")]),
            help,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn search_matches_words_and_never_executes_an_unmatched_action() {
        let mut palette = Palette::default();
        for c in "CI failing".chars() {
            palette.on_key(key(KeyCode::Char(c)));
        }
        assert!(matches!(
            palette.on_key(key(KeyCode::Enter)),
            Outcome::Run(Action::Key('f'))
        ));
        palette.on_key(key(KeyCode::Char('z')));
        assert!(matches!(palette.on_key(key(KeyCode::Enter)), Outcome::Keep));
        assert!(matches!(palette.on_key(key(KeyCode::Esc)), Outcome::Close));
    }

    #[test]
    fn navigation_is_bounded_and_typing_resets_the_selection() {
        let mut palette = Palette::default();
        palette.on_key(key(KeyCode::End));
        assert!(matches!(
            palette.on_key(key(KeyCode::Enter)),
            Outcome::Run(Action::Key('q'))
        ));
        for c in "full table".chars() {
            palette.on_key(key(KeyCode::Char(c)));
        }
        palette.on_key(key(KeyCode::Down));
        assert!(matches!(
            palette.on_key(key(KeyCode::Enter)),
            Outcome::Run(Action::Full)
        ));
    }
}
