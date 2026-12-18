// Copyright 2026 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::BTreeSet;
use std::io;
use std::io::IsTerminal as _;
use std::ops::RangeInclusive;
use std::pin::pin;

use ansi_to_tui::IntoText as _;
use clap_complete::ArgValueCompleter;
use crossterm::event::KeyCode;
use crossterm::event::KeyModifiers;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::backend::Timestamp;
use jj_lib::commit::Commit;
use jj_lib::graph::GraphNode;
use jj_lib::graph::TopoGroupedGraph;
use jj_lib::repo::Repo as _;
use jj_lib::revset::Revset;
use jj_lib::time_util::DateTimeExpressionParseError;
use jj_lib::time_util::parse_datetime_expression;
use ratatui::Frame;
use ratatui::layout::Constraint;
use ratatui::layout::Layout;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::style::Stylize as _;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::text::Text;
use ratatui::widgets::List;
use ratatui::widgets::ListState;
use rustyline::error::ReadlineError;
use tracing::instrument;

use super::metaedit;
use crate::cli_util::CommandHelper;
use crate::cli_util::RevisionArg;
use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::internal_error;
use crate::command_error::user_error;
use crate::complete;
use crate::formatter::Formatter;
use crate::formatter::FormatterExt as _;
use crate::graphlog::GraphRenderer;
use crate::graphlog::GraphStyle;
use crate::graphlog::get_graph_renderer;
use crate::templater::TemplateRenderer;
use crate::tui_util;
use crate::tui_util::Action;
use crate::ui::Ui;

/// Interactively set exact timestamps on revisions
#[derive(clap::Args, Clone, Debug)]
pub(crate) struct RedateArgs {
    /// The revisions to redate
    #[arg(value_name = "REVSETS")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_mutable))]
    revisions_pos: Vec<RevisionArg>,

    #[arg(short = 'r', hide = true, value_name = "REVSETS")]
    #[arg(add = ArgValueCompleter::new(complete::revset_expression_mutable))]
    revisions_opt: Vec<RevisionArg>,

    /// Set the timestamp without prompting
    ///
    /// Accepts exact timestamps and local-time expressions such as `now`,
    /// `yesterday 5pm`, or `2026-08-28 14:30 +03:00`.
    #[arg(long, value_name = "TIMESTAMP", value_parser = parse_timestamp_arg)]
    timestamp: Option<Timestamp>,

    /// Sign the rewritten revisions
    #[arg(long)]
    sign: bool,
}

#[instrument(skip_all)]
pub(crate) async fn cmd_redate(
    ui: &mut Ui,
    command: &CommandHelper,
    args: &RedateArgs,
) -> Result<(), CommandError> {
    let mut workspace_command = command.workspace_helper(ui).await?;
    if args.sign && !workspace_command.repo().store().signer().can_sign() {
        return Err(user_error("No signing backend configured").hinted(
            "For configuring a signing backend, see \
             https://docs.jj-vcs.dev/latest/config/#commit-signing",
        ));
    }
    let has_revisions = !args.revisions_pos.is_empty() || !args.revisions_opt.is_empty();
    let select = !has_revisions && io::stdin().is_terminal() && io::stdout().is_terminal();
    if (select || args.timestamp.is_none()) && !ui.can_prompt() {
        return Err(user_error("Cannot prompt for redate input")
            .hinted("Run from a terminal, set JJ_INTERACTIVE=1, or pass --timestamp"));
    }

    let commit_ids = if select {
        // As in arrange, hyperlinks can swallow the rest of the line in ansi-to-tui
        workspace_command.add_hyperlink_template_overrides_for_arrange();
        let revset = workspace_command.settings().get_string("revsets.redate")?;
        let revset = workspace_command
            .parse_revset(ui, &RevisionArg::from(revset))?
            .evaluate()
            .await?;
        let Some(ids) = select_revisions(ui, &workspace_command, revset.as_ref()).await? else {
            return Ok(());
        };
        ids
    } else {
        let expression = if has_revisions {
            workspace_command
                .parse_union_revsets(ui, &[&*args.revisions_pos, &*args.revisions_opt].concat())?
        } else {
            workspace_command.parse_revset(ui, &RevisionArg::AT)?
        };
        expression
            .evaluate_to_commit_ids()
            .await?
            .try_collect()
            .await?
    };
    if commit_ids.is_empty() {
        writeln!(ui.status(), "No revisions to redate.")?;
        return Ok(());
    }
    workspace_command.check_rewritable(&commit_ids).await?;
    let timestamp = if let Some(timestamp) = args.timestamp {
        timestamp
    } else {
        let timestamp = prompt_timestamp(ui)?;
        let zoned = timestamp.to_zoned().map_err(internal_error)?;
        let display = zoned.strftime("%Y-%m-%dT%H:%M:%S%.f%:z");
        let count = commit_ids.len();
        let noun = if count == 1 { "revision" } else { "revisions" };
        if !ui.prompt_yes_no(&format!("Redate {count} {noun} to {display}?"), Some(true))? {
            return Ok(());
        }
        timestamp
    };
    metaedit::redate_commits(ui, &mut workspace_command, commit_ids, timestamp, args.sign).await
}

async fn select_revisions(
    ui: &Ui,
    workspace_command: &WorkspaceCommandHelper,
    revset: &dyn Revset,
) -> Result<Option<Vec<CommitId>>, CommandError> {
    let store = workspace_command.repo().store();
    let stream = TopoGroupedGraph::new(revset.stream_graph(), |id| id)
        .stream()
        .map(async |node| {
            let (id, edges) = node?;
            let commit = store.get_commit_async(&id).await?;
            Ok::<_, CommandError>(((id, edges), commit))
        })
        .buffered(store.concurrency());
    let mut stream = pin!(stream.peekable());
    if stream.as_mut().peek().await.is_none() {
        return Ok(Some(vec![]));
    }

    let settings = workspace_command.settings();
    let language = workspace_command.commit_template_language();
    let template: TemplateRenderer<Commit> = workspace_command
        .parse_template(ui, &language, &settings.get_string("templates.redate")?)?
        .labeled(["redate", "commit"]);
    let node_template: TemplateRenderer<Option<Commit>> = workspace_command
        .parse_template(ui, &language, &settings.get_string("templates.log_node")?)?
        .labeled(["redate", "commit", "node"]);
    let mut graph = RevisionGraph::new(ui, GraphStyle::from_settings(settings)?);
    let mut message = vec![];
    while let Some((node, commit)) = stream.try_next().await? {
        message.clear();
        message.extend_from_slice(b"[ ] ");
        template.format(&commit, ui.new_formatter(&mut message).as_mut())?;
        let timestamp = commit
            .committer()
            .timestamp
            .to_zoned()
            .map_err(internal_error)?
            .strftime("%Y-%m-%d %H:%M")
            .to_string();
        let commit = Some(commit);
        graph.add_node(
            node,
            timestamp,
            &|formatter| node_template.format(&commit, formatter),
            &String::from_utf8_lossy(&message),
        )?;
    }

    let selector = graph.into_selector()?;
    let count = selector.rows.len();
    let state = tui_util::run(
        SelectorState::default(),
        |frame, state| selector.render(frame, state),
        |key, state| state.handle_key(key.code, key.modifiers, count),
    )?;
    Ok(state.map(|state| {
        selector
            .rows
            .into_iter()
            .enumerate()
            .filter_map(|(i, row)| state.selected.contains(&i).then_some(row.commit_id))
            .collect()
    }))
}

struct RevisionRow {
    commit_id: CommitId,
    timestamp: String,
    line: usize,
    column: usize,
}

/// Render each node once. A graph row can have leading edges and any number
/// of description lines, but only its node line is selectable.
struct RevisionGraph<'ui> {
    ui: &'ui Ui,
    renderer: GraphRenderer<'ui, CommitId>,
    buffer: Vec<u8>,
    rows: Vec<RevisionRow>,
    lines: Vec<Line<'static>>,
}

impl<'ui> RevisionGraph<'ui> {
    fn new(ui: &'ui Ui, style: GraphStyle) -> Self {
        Self {
            ui,
            renderer: get_graph_renderer(ui, style),
            buffer: vec![],
            rows: vec![],
            lines: vec![],
        }
    }

    fn add_node(
        &mut self,
        (commit_id, edges): GraphNode<CommitId>,
        timestamp: String,
        render_node: &dyn Fn(&mut dyn Formatter) -> io::Result<()>,
        message: &str,
    ) -> Result<(), CommandError> {
        self.buffer.clear();
        self.renderer.render_row(
            self.ui.new_formatter(&mut self.buffer).as_mut(),
            &commit_id,
            &edges,
            render_node,
            message,
        )?;
        // Match the entire first message, not marker-like text in a custom
        // node glyph. renderdag trims trailing whitespace from each line.
        let first = message.lines().next().unwrap_or_default().trim_end();
        let output = String::from_utf8_lossy(&self.buffer);
        let (offset, prefix) = output
            .lines()
            .enumerate()
            .find_map(|(i, line)| line.strip_suffix(first).map(|prefix| (i, prefix)))
            .ok_or_else(|| internal_error("Missing message in rendered graph row"))?;
        self.rows.push(RevisionRow {
            commit_id,
            timestamp,
            line: self.lines.len() + offset,
            column: prefix.into_text().map_err(internal_error)?.width(),
        });
        self.lines
            .extend(self.buffer.into_text().map_err(internal_error)?.lines);
        Ok(())
    }

    fn into_selector(mut self) -> Result<Selector, CommandError> {
        self.buffer.clear();
        write!(
            self.ui
                .new_formatter(&mut self.buffer)
                .labeled("redate")
                .labeled("selection")
                .labeled("selected"),
            "[●]"
        )?;
        Ok(Selector {
            rows: self.rows,
            list: List::new(self.lines)
                .scroll_padding(2)
                .highlight_style(Style::new().reversed()),
            marker: self.buffer.into_text().map_err(internal_error)?,
            help: tui_util::key_help_line(SELECTOR_HELP),
            compact_help: tui_util::key_help_line(SELECTOR_HELP_COMPACT),
        })
    }
}

const SELECTOR_HELP: &[(&str, &str)] = &[
    ("↑↓/jk", "move"),
    ("⇧↑↓", "range"),
    ("space", "toggle"),
    ("a", "all/none"),
    ("c", "confirm"),
    ("q", "cancel"),
];

const SELECTOR_HELP_COMPACT: &[(&str, &str)] = &[
    ("↑↓", "move"),
    ("⇧↑↓", "range"),
    ("space", "toggle"),
    ("c", "confirm"),
];

struct Selector {
    rows: Vec<RevisionRow>,
    list: List<'static>,
    marker: Text<'static>,
    help: Line<'static>,
    compact_help: Line<'static>,
}

impl Selector {
    fn render(&self, frame: &mut Frame<'_>, state: &mut SelectorState) {
        let [header, body, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        let current = &self.rows[state.cursor];
        let timestamp_width = if header.width >= 65 { 29 } else { 0 };
        let [title, date] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(timestamp_width)])
                .areas(header);
        frame
            .buffer_mut()
            .set_style(header, Style::new().reversed());
        frame.render_widget(
            Line::from(vec![
                " Redate revisions".bold(),
                Span::raw(format!(
                    "  {}/{} selected",
                    state.selected_count(),
                    self.rows.len()
                )),
            ]),
            title,
        );
        if !date.is_empty() {
            frame.render_widget(
                Line::from(format!("committed  {} ", current.timestamp)).right_aligned(),
                date,
            );
        }

        // One list item per physical line lets ratatui scroll to and highlight
        // just the node, even if a revision is taller than the viewport
        state.list.select(Some(current.line));
        frame.render_stateful_widget(&self.list, body, &mut state.list);
        let top = state.list.offset();
        let start = self.rows.partition_point(|row| row.line < top);
        for (i, row) in self.rows.iter().enumerate().skip(start) {
            let y = row.line - top;
            if y >= usize::from(body.height) {
                break;
            }
            if state.is_selected(i) && row.column < usize::from(body.width) {
                let x = row.column as u16;
                frame.render_widget(
                    &self.marker,
                    Rect::new(body.x + x, body.y + y as u16, (body.width - x).min(3), 1),
                );
            }
        }

        if state.invalid {
            frame.render_widget("Select at least one revision".red(), footer);
        } else if self.help.width() <= usize::from(footer.width) {
            frame.render_widget(&self.help, footer);
        } else {
            frame.render_widget(&self.compact_help, footer);
        }
    }
}

#[derive(Default)]
struct SelectorState {
    list: ListState,
    cursor: usize,
    selected: BTreeSet<usize>,
    // While Shift is held, overlay a range without copying the prior selection
    anchor: Option<usize>,
    invalid: bool,
}

impl SelectorState {
    fn range(&self) -> Option<RangeInclusive<usize>> {
        self.anchor.map(|i| i.min(self.cursor)..=i.max(self.cursor))
    }

    fn is_selected(&self, index: usize) -> bool {
        self.selected.contains(&index) || self.range().is_some_and(|range| range.contains(&index))
    }

    fn selected_count(&self) -> usize {
        let Some(range) = self.range() else {
            return self.selected.len();
        };
        self.selected.len() + (range.end() - range.start() + 1) - self.selected.range(range).count()
    }

    fn finish_range(&mut self) {
        if let Some(range) = self.range() {
            self.selected.extend(range);
            self.anchor = None;
        }
    }

    fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers, row_count: usize) -> Action {
        match (code, modifiers) {
            (KeyCode::Esc, KeyModifiers::NONE) => return Action::Cancel,
            (KeyCode::Char('c'), KeyModifiers::NONE) => {
                self.finish_range();
                if !self.selected.is_empty() {
                    return Action::Submit;
                }
                self.invalid = true;
            }
            (KeyCode::Char(' '), KeyModifiers::NONE) => {
                self.finish_range();
                if !self.selected.insert(self.cursor) {
                    self.selected.remove(&self.cursor);
                }
                self.invalid = false;
            }
            (KeyCode::Char('a'), KeyModifiers::NONE) => {
                if self.selected_count() == row_count {
                    self.selected.clear();
                } else {
                    self.selected.extend(0..row_count);
                }
                self.anchor = None;
                self.invalid = false;
            }
            (_, KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                let extend = modifiers == KeyModifiers::SHIFT;
                let next = match code {
                    KeyCode::Char('J' | 'K') if !extend => return Action::Continue,
                    KeyCode::Down | KeyCode::Char('j' | 'J') => {
                        (self.cursor + 1).min(row_count - 1)
                    }
                    KeyCode::Up | KeyCode::Char('k' | 'K') => self.cursor.saturating_sub(1),
                    KeyCode::Home => 0,
                    KeyCode::End => row_count - 1,
                    _ => return Action::Continue,
                };
                if !extend {
                    self.finish_range();
                } else if next != self.cursor {
                    self.anchor.get_or_insert(self.cursor);
                    self.invalid = false;
                }
                self.cursor = next;
            }
            _ => {}
        }
        Action::Continue
    }
}

fn prompt_timestamp(ui: &Ui) -> Result<Timestamp, CommandError> {
    let now = jiff::ZonedDateTime::now();
    writeln!(
        ui.hint_default(),
        "Enter a local date and time, such as `yesterday 5pm`, or an exact timestamp."
    )?;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Ok(
            ui.prompt_choice_with("Timestamp [now]", Some("now"), |input| {
                parse_datetime_expression(input, now.clone())
            })?,
        );
    }

    let mut editor = rustyline::DefaultEditor::new().map_err(internal_error)?;
    loop {
        let input = editor
            .readline("Timestamp [now]: ")
            .map_err(|error| match error {
                ReadlineError::Eof | ReadlineError::Interrupted => {
                    user_error("Timestamp input canceled")
                }
                ReadlineError::Io(error) => error.into(),
                error => internal_error(error),
            })?;
        let input = input.trim();
        let input = if input.is_empty() { "now" } else { input };
        match parse_datetime_expression(input, now.clone()) {
            Ok(timestamp) => return Ok(timestamp),
            Err(error) => writeln!(ui.warning_no_heading(), "{error}")?,
        }
    }
}

fn parse_timestamp_arg(input: &str) -> Result<Timestamp, DateTimeExpressionParseError> {
    parse_datetime_expression(input, jiff::ZonedDateTime::now())
}

#[cfg(test)]
mod tests {
    use jj_lib::graph::GraphEdge;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;

    use super::*;

    fn selected(state: &SelectorState) -> BTreeSet<usize> {
        let selection = (0..5)
            .filter(|&i| state.is_selected(i))
            .collect::<BTreeSet<_>>();
        assert_eq!(state.selected_count(), selection.len());
        selection
    }

    #[test]
    fn test_selector_navigation_and_submit() {
        let mut state = SelectorState::default();
        assert_eq!(
            state.handle_key(KeyCode::Down, KeyModifiers::NONE, 3),
            Action::Continue
        );
        assert_eq!(state.cursor, 1);
        state.handle_key(KeyCode::Char(' '), KeyModifiers::NONE, 3);
        state.handle_key(KeyCode::Down, KeyModifiers::NONE, 3);
        state.handle_key(KeyCode::Char(' '), KeyModifiers::NONE, 3);
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE, 3),
            Action::Continue
        );
        assert_eq!(
            state.handle_key(KeyCode::Char('c'), KeyModifiers::NONE, 3),
            Action::Submit
        );
        assert_eq!(state.selected, BTreeSet::from([1, 2]));
    }

    #[test]
    fn test_selector_bulk_and_boundary_navigation() {
        let mut state = SelectorState::default();
        state.handle_key(KeyCode::End, KeyModifiers::NONE, 3);
        assert_eq!(state.cursor, 2);
        state.handle_key(KeyCode::Home, KeyModifiers::NONE, 3);
        assert_eq!(state.cursor, 0);

        state.handle_key(KeyCode::Char('a'), KeyModifiers::NONE, 3);
        assert_eq!(state.selected, BTreeSet::from([0, 1, 2]));
        state.handle_key(KeyCode::Char('a'), KeyModifiers::NONE, 3);
        assert!(state.selected.is_empty());

        state.handle_key(KeyCode::Char(' '), KeyModifiers::NONE, 3);
        assert_eq!(
            state.handle_key(KeyCode::Char('c'), KeyModifiers::NONE, 3),
            Action::Submit
        );
        assert_eq!(state.selected, BTreeSet::from([0]));
    }

    #[test]
    fn test_selector_extends_and_shrinks_ranges() {
        let mut state = SelectorState::default();
        state.handle_key(KeyCode::Char(' '), KeyModifiers::NONE, 5);
        state.handle_key(KeyCode::Down, KeyModifiers::NONE, 5);
        state.handle_key(KeyCode::Down, KeyModifiers::NONE, 5);

        state.handle_key(KeyCode::Down, KeyModifiers::SHIFT, 5);
        assert_eq!(state.cursor, 3);
        assert_eq!(selected(&state), BTreeSet::from([0, 2, 3]));
        state.handle_key(KeyCode::Char('J'), KeyModifiers::SHIFT, 5);
        assert_eq!(selected(&state), BTreeSet::from([0, 2, 3, 4]));
        state.handle_key(KeyCode::Up, KeyModifiers::SHIFT, 5);
        assert_eq!(selected(&state), BTreeSet::from([0, 2, 3]));
        state.handle_key(KeyCode::Char('K'), KeyModifiers::SHIFT, 5);
        assert_eq!(selected(&state), BTreeSet::from([0, 2]));
        state.handle_key(KeyCode::Home, KeyModifiers::SHIFT, 5);
        assert_eq!(selected(&state), BTreeSet::from([0, 1, 2]));

        state.handle_key(KeyCode::End, KeyModifiers::NONE, 5);
        state.handle_key(KeyCode::Up, KeyModifiers::SHIFT, 5);
        assert_eq!(selected(&state), BTreeSet::from([0, 1, 2, 3, 4]));
        assert_eq!(
            state.handle_key(KeyCode::Char('c'), KeyModifiers::NONE, 5),
            Action::Submit
        );
        assert_eq!(state.selected, BTreeSet::from([0, 1, 2, 3, 4]));
    }

    #[test]
    fn test_selector_requires_selection() {
        let mut state = SelectorState::default();
        assert_eq!(
            state.handle_key(KeyCode::Char('c'), KeyModifiers::NONE, 1),
            Action::Continue
        );
        assert!(state.invalid);
        state.handle_key(KeyCode::Char(' '), KeyModifiers::NONE, 1);
        assert!(!state.invalid);
    }

    #[test]
    fn test_render_selector_keeps_tall_revision_visible() -> Result<(), CommandError> {
        let ui = Ui::null();
        let mut graph = RevisionGraph::new(&ui, GraphStyle::Ascii);
        graph.add_node(
            (CommitId::from_hex("11"), vec![]),
            "2004-01-01 00:00".to_owned(),
            &|formatter| write!(formatter, "o"),
            &format!("[ ] {}", "long description\n".repeat(20)),
        )?;
        let selector = graph.into_selector()?;
        let mut state = SelectorState::default();
        for height in 3..=6 {
            let mut terminal = Terminal::new(TestBackend::new(80, height)).unwrap();
            terminal
                .draw(|frame| selector.render(frame, &mut state))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let marker: String = (3..6).map(|x| buffer[(x, 1)].symbol()).collect();
            assert_eq!(
                marker, "[ ]",
                "missing revision at terminal height {height}"
            );
            assert!(buffer[(0, 1)].modifier.contains(Modifier::REVERSED));
        }
        Ok(())
    }

    #[test]
    fn test_selector_scrolls_to_node_not_template_marker() -> Result<(), CommandError> {
        let ui = Ui::null();
        for style in [
            GraphStyle::Ascii,
            GraphStyle::AsciiLarge,
            GraphStyle::Square,
            GraphStyle::Curved,
        ] {
            let mut graph = RevisionGraph::new(&ui, style);
            let root = CommitId::from_hex("00");
            graph.add_node(
                (
                    CommitId::from_hex("11"),
                    vec![GraphEdge::direct(root.clone())],
                ),
                "2004-01-01 00:00".to_owned(),
                &|formatter| write!(formatter, "@"),
                "[ ] first\n[ ] not a node\ntrailing line\n",
            )?;
            graph.add_node(
                (root, vec![]),
                "2003-01-01 00:00".to_owned(),
                &|formatter| formatter.raw()?.write_all(b"\x1b[32m[ ]\x1b[0m"),
                "[ ] \x1b[33msecond\x1b[0m   \n[ ] more\n",
            )?;
            let selector = graph.into_selector()?;
            let mut state = SelectorState::default();
            let mut terminal = Terminal::new(TestBackend::new(40, 3)).unwrap();
            state.handle_key(KeyCode::Down, KeyModifiers::SHIFT, 2);
            terminal
                .draw(|frame| selector.render(frame, &mut state))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let line: String = (0..40).map(|x| buffer[(x, 1)].symbol()).collect();
            assert!(
                line.starts_with("[ ]") && line.trim_end().ends_with("[●] second"),
                "{style:?}: {line:?}"
            );
            assert!(buffer[(0, 1)].modifier.contains(Modifier::REVERSED));
        }
        Ok(())
    }

    #[test]
    fn test_render_revision_graph() -> Result<(), CommandError> {
        let root_id = CommitId::from_hex("00");
        let left_id = CommitId::from_hex("11");
        let right_id = CommitId::from_hex("22");
        let merge_id = CommitId::from_hex("33");
        let ui = Ui::null();
        let mut graph = RevisionGraph::new(&ui, GraphStyle::Ascii);
        for (id, edges, glyph, message, year) in [
            (
                merge_id,
                vec![
                    GraphEdge::direct(left_id.clone()),
                    GraphEdge::direct(right_id.clone()),
                ],
                "@",
                "[ ] merge",
                2004,
            ),
            (
                right_id,
                vec![GraphEdge::direct(root_id.clone())],
                "o",
                "[ ] right",
                2003,
            ),
            (
                left_id,
                vec![GraphEdge::direct(root_id.clone())],
                "o",
                "[ ] left",
                2002,
            ),
            (root_id, vec![], "o", "[ ] root", 2001),
        ] {
            graph.add_node(
                (id, edges),
                format!("{year}-01-01 00:00"),
                &|formatter| write!(formatter, "{glyph}"),
                message,
            )?;
        }
        let selector = graph.into_selector()?;
        let render_selector_snapshot = |width, height| {
            let mut state = SelectorState::default();
            state.selected.insert(1);
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| selector.render(frame, &mut state))
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert!((0..width).all(|x| buffer[(x, 1)].modifier.contains(Modifier::REVERSED)));
            assert!(!buffer[(0, 2)].modifier.contains(Modifier::REVERSED));
            assert!(!buffer[(0, 3)].modifier.contains(Modifier::REVERSED));
            let mut output = String::new();
            for y in 0..buffer.area.height {
                let mut line = String::new();
                for x in 0..buffer.area.width {
                    line.push_str(buffer[(x, y)].symbol());
                }
                output.push_str(line.trim_end());
                output.push('\n');
            }
            output
        };
        let output = render_selector_snapshot(80, 9);
        insta::assert_snapshot!(output, @r"
         Redate revisions  1/4 selected                     committed  2004-01-01 00:00
        @    [ ] merge
        |\
        | o  [●] right
        o |  [ ] left
        |/
        o  [ ] root

        ↑↓/jk move • ⇧↑↓ range • space toggle • a all/none • c confirm • q cancel
        ");

        let output = render_selector_snapshot(50, 9);
        insta::assert_snapshot!(output, @r"
         Redate revisions  1/4 selected
        @    [ ] merge
        |\
        | o  [●] right
        o |  [ ] left
        |/
        o  [ ] root

        ↑↓ move • ⇧↑↓ range • space toggle • c confirm
        ");
        Ok(())
    }
}
