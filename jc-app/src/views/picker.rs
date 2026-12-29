use gpui::*;
use gpui_component::ActiveTheme;
use gpui_component::highlighter::SyntaxHighlighter;
use gpui_component::input::{Input, InputEvent, InputState, Rope};
use gpui_component::{VirtualListScrollHandle, v_virtual_list};
use jc_core::cira::{self, Marker};
use jc_core::todo::{SessionKey, SessionStatus, TodoDocument};
use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::language::Language;
use crate::outline::{OutlineItem, compute_outline};
use crate::views::code_view::CodeView;
use crate::views::project_state::ProjectState;
use crate::views::session_state::SessionId;
use crate::views::todo_view::TodoView;

actions!(
  picker,
  [
    ConfirmPicker,
    CancelPicker,
    SelectNextItem,
    SelectPrevItem,
    SelectPageDown,
    SelectPageUp,
    DeletePickerItem,
    OpenPicker,
    DrillDownPicker,
    ProjectActionsPicker,
    ShowSessionPicker,
    SearchLines,
  ]
);

pub fn init(cx: &mut App) {
  cx.bind_keys([
    KeyBinding::new("enter", ConfirmPicker, Some("Picker")),
    KeyBinding::new("escape", CancelPicker, Some("Picker")),
    KeyBinding::new("ctrl-c", CancelPicker, Some("Picker")),
    KeyBinding::new("down", SelectNextItem, Some("Picker")),
    KeyBinding::new("ctrl-n", SelectNextItem, Some("Picker")),
    KeyBinding::new("up", SelectPrevItem, Some("Picker")),
    KeyBinding::new("ctrl-p", SelectPrevItem, Some("Picker")),
    KeyBinding::new("pagedown", SelectPageDown, Some("Picker")),
    KeyBinding::new("pageup", SelectPageUp, Some("Picker")),
    KeyBinding::new("cmd-shift-backspace", DeletePickerItem, Some("Picker")),
    KeyBinding::new("cmd-o", OpenPicker, Some("Workspace")),
    KeyBinding::new("cmd-shift-o", DrillDownPicker, Some("Workspace")),
    KeyBinding::new("cmd-f", SearchLines, Some("Workspace")),
    // Also bind in "Input" context so our SearchLines takes precedence over
    // gpui-component's built-in Search action (which opens the editor's find
    // panel). Since this binding is registered after gpui_component::init(),
    // it has a higher index and wins at the same context depth.
    KeyBinding::new("cmd-f", SearchLines, Some("Input")),
  ]);
}

const MAX_VISIBLE_RESULTS: usize = 200;

/// Fixed-width, right-aligned marker column used in session picker rows.
fn picker_marker_base() -> Div {
  div().text_xs().font_weight(FontWeight::BOLD).w(px(22.0)).flex_shrink_0().flex().justify_end()
}

/// The mark of a TODO.md session that is not running: yellow to adopt, grey
/// when disabled. A running session's `Marker` must never share it, or a live
/// session reads as a disabled one (Cira PLAN TMUX-17).
const UNADOPTED_GLYPH: &str = "~";

/// A small `marker label` pair for footer legends.
fn legend_item(marker: &str, marker_color: Hsla, label: &str, label_color: Hsla) -> Div {
  div().flex().items_center().gap_0p5().children([
    div().text_color(marker_color).font_weight(FontWeight::BOLD).child(marker.to_string()),
    div().text_color(label_color).child(label.to_string()),
  ])
}

pub fn fuzzy_match(query_lower: &[char], candidate: &str) -> Option<i64> {
  if query_lower.is_empty() {
    return Some(0);
  }

  let mut qi = 0;
  let mut score: i64 = 0;
  let mut prev_match = false;
  let mut prev_char = '/';

  for (ci, ch) in candidate.chars().enumerate() {
    let ch_lower = ch.to_lowercase().next().unwrap_or(ch);
    if qi < query_lower.len() && ch_lower == query_lower[qi] {
      score += 1;
      if prev_match {
        score += 5;
      }
      if ci == 0 || prev_char == '/' {
        score += 10;
      }
      if ci < 5 {
        score += 3;
      }
      qi += 1;
      prev_match = true;
    } else {
      prev_match = false;
    }
    prev_char = ch;
  }

  if qi == query_lower.len() { Some(score) } else { None }
}

pub trait PickerDelegate: 'static {
  fn items(&self) -> &[String];
  fn confirm(&mut self, index: usize, window: &mut Window, cx: &mut Context<PickerState<Self>>)
  where
    Self: Sized;
  fn dismiss(&mut self, _window: &mut Window, _cx: &mut Context<PickerState<Self>>)
  where
    Self: Sized,
  {
  }
  fn delete(&mut self, _index: usize, _window: &mut Window, _cx: &mut Context<PickerState<Self>>)
  where
    Self: Sized,
  {
  }

  /// Return filtered (index, score) pairs. Default: fuzzy match on items().
  fn filter(&self, query_lower: &[char]) -> Vec<FilteredItem> {
    let mut result = Vec::new();
    for (index, item) in self.items().iter().enumerate() {
      if let Some(score) = fuzzy_match(query_lower, item) {
        result.push(FilteredItem { index, score });
      }
    }
    result
  }

  /// Render a single item row. Override for custom formatting (e.g. indentation).
  fn render_item(&self, index: usize, selected: bool, cx: &App) -> Div {
    let theme = cx.theme();
    let label = &self.items()[index];
    let row = div().px_2().py(px(3.0)).text_sm().font_family("Lilex");
    let row = if selected { row.bg(theme.accent).text_color(theme.accent_foreground) } else { row };
    row.child(label.clone())
  }

  /// Optional footer shown below the results list (e.g. a legend).
  fn render_footer(&self, _cx: &App) -> Option<Div> {
    None
  }
}

pub enum PickerEvent {
  Confirmed,
  Dismissed,
}

impl<D: PickerDelegate> EventEmitter<PickerEvent> for PickerState<D> {}

pub struct FilteredItem {
  pub index: usize,
  pub score: i64,
}

pub struct PickerState<D: PickerDelegate> {
  delegate: D,
  query_input: Entity<InputState>,
  filtered: Vec<FilteredItem>,
  selected_index: usize,
  focus: FocusHandle,
  scroll_handle: VirtualListScrollHandle,
  _subscription: Subscription,
}

impl<D: PickerDelegate> PickerState<D> {
  pub fn new(delegate: D, window: &mut Window, cx: &mut Context<Self>) -> Self {
    let query_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search..."));

    let subscription = cx.subscribe(&query_input, |this: &mut Self, _, event: &InputEvent, cx| {
      if matches!(event, InputEvent::Change) {
        this.refilter(cx);
        cx.notify();
      }
    });

    let mut state = Self {
      delegate,
      query_input,
      filtered: Vec::new(),
      selected_index: 0,
      focus: cx.focus_handle(),
      scroll_handle: VirtualListScrollHandle::new(),
      _subscription: subscription,
    };
    state.refilter(cx);
    state
  }

  pub fn delegate(&self) -> &D {
    &self.delegate
  }

  pub fn input_focus_handle(&self, cx: &App) -> FocusHandle {
    self.query_input.read(cx).focus_handle(cx)
  }

  fn refilter(&mut self, cx: &App) {
    let query = self.query_input.read(cx).value().as_ref().to_string();
    let query_lower: Vec<char> = query.chars().flat_map(|c| c.to_lowercase()).collect();
    self.filtered = self.delegate.filter(&query_lower);
    self.filtered.sort_by_key(|b| std::cmp::Reverse(b.score));
    self.selected_index = 0;
  }

  fn select_next(&mut self, _: &SelectNextItem, _window: &mut Window, cx: &mut Context<Self>) {
    if !self.filtered.is_empty() {
      self.selected_index = (self.selected_index + 1) % self.filtered.len();
      self.scroll_handle.scroll_to_item(self.selected_index, ScrollStrategy::Top);
      cx.notify();
    }
  }

  fn select_prev(&mut self, _: &SelectPrevItem, _window: &mut Window, cx: &mut Context<Self>) {
    if !self.filtered.is_empty() {
      self.selected_index =
        if self.selected_index == 0 { self.filtered.len() - 1 } else { self.selected_index - 1 };
      self.scroll_handle.scroll_to_item(self.selected_index, ScrollStrategy::Top);
      cx.notify();
    }
  }

  fn select_page_down(&mut self, _: &SelectPageDown, _window: &mut Window, cx: &mut Context<Self>) {
    if !self.filtered.is_empty() {
      self.selected_index = (self.selected_index + 10).min(self.filtered.len() - 1);
      self.scroll_handle.scroll_to_item(self.selected_index, ScrollStrategy::Top);
      cx.notify();
    }
  }

  fn select_page_up(&mut self, _: &SelectPageUp, _window: &mut Window, cx: &mut Context<Self>) {
    if !self.filtered.is_empty() {
      self.selected_index = self.selected_index.saturating_sub(10);
      self.scroll_handle.scroll_to_item(self.selected_index, ScrollStrategy::Top);
      cx.notify();
    }
  }

  fn confirm_selected(&mut self, _: &ConfirmPicker, window: &mut Window, cx: &mut Context<Self>) {
    if let Some(item) = self.filtered.get(self.selected_index) {
      let index = item.index;
      self.delegate.confirm(index, window, cx);
      cx.emit(PickerEvent::Confirmed);
    }
  }

  fn delete_selected(&mut self, _: &DeletePickerItem, window: &mut Window, cx: &mut Context<Self>) {
    if let Some(item) = self.filtered.get(self.selected_index) {
      let index = item.index;
      self.delegate.delete(index, window, cx);
    }
  }

  fn cancel(&mut self, _: &CancelPicker, window: &mut Window, cx: &mut Context<Self>) {
    self.delegate.dismiss(window, cx);
    cx.emit(PickerEvent::Dismissed);
  }
}

impl<D: PickerDelegate> Focusable for PickerState<D> {
  fn focus_handle(&self, _: &App) -> FocusHandle {
    self.focus.clone()
  }
}

impl<D: PickerDelegate> Render for PickerState<D> {
  fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let theme = cx.theme();

    let item_count = self.filtered.len().min(MAX_VISIBLE_RESULTS);

    // Each item: text_sm (~14px) + py(3px) top+bottom = ~20px per row.
    let item_height = px(26.0);
    let item_sizes: Rc<Vec<Size<Pixels>>> = Rc::new(vec![size(px(500.0), item_height); item_count]);

    let is_empty = self.filtered.is_empty();

    div()
      .id("picker")
      .key_context("Picker")
      .track_focus(&self.focus)
      .on_action(cx.listener(Self::confirm_selected))
      .on_action(cx.listener(Self::cancel))
      .on_action(cx.listener(Self::select_next))
      .on_action(cx.listener(Self::select_prev))
      .on_action(cx.listener(Self::select_page_down))
      .on_action(cx.listener(Self::select_page_up))
      .on_action(cx.listener(Self::delete_selected))
      .font_family("Lilex")
      .w(px(500.0))
      .max_h_full()
      .bg(theme.background)
      .border_1()
      .border_color(theme.border)
      .rounded_md()
      .overflow_hidden()
      .flex()
      .flex_col()
      .shadow_lg()
      .child(
        div()
          .p_2()
          .border_b_1()
          .border_color(theme.border)
          .child(Input::new(&self.query_input).appearance(false)),
      )
      .child(if is_empty {
        div()
          .id("picker-results")
          .child(
            div().px_2().py_1().text_sm().text_color(theme.muted_foreground).child("No matches"),
          )
          .into_any_element()
      } else {
        v_virtual_list(
          cx.entity(),
          "picker-results",
          item_sizes,
          move |this: &mut Self, visible_range: Range<usize>, _window, cx| {
            visible_range
              .map(|i| {
                let fi = &this.filtered[i];
                let selected = i == this.selected_index;
                this
                  .delegate
                  .render_item(fi.index, selected, cx)
                  .id(("picker-item", i))
                  .cursor_pointer()
                  .on_click(cx.listener(move |this, _, window, cx| {
                    this.selected_index = i;
                    this.confirm_selected(&ConfirmPicker, window, cx);
                  }))
              })
              .collect()
          },
        )
        .track_scroll(&self.scroll_handle)
        .flex_1()
        .into_any_element()
      })
      .children(
        self
          .delegate
          .render_footer(cx)
          .map(|footer| footer.border_t_1().border_color(theme.border)),
      )
  }
}

// ---------------------------------------------------------------------------
// OpenPickerDelegate (replaces FilePickerDelegate + ViewPickerDelegate)
// ---------------------------------------------------------------------------

use crate::views::pane::PaneContentKind;

pub enum OpenPickerResult {
  SwitchPane(PaneContentKind),
  OpenFile, // file already opened in code_view by confirm()
}

pub struct OpenPickerDelegate {
  labels: Vec<String>,
  /// First N items are panes (those `PaneContentKind::offered`), rest are files.
  pane_count: usize,
  kinds: Vec<PaneContentKind>,
  code_view: Entity<CodeView>,
  project_path: PathBuf,
  modified_files: HashSet<String>,
  recent_indices: Vec<usize>,
  result: Option<OpenPickerResult>,
}

impl OpenPickerDelegate {
  pub fn new(
    project_path: PathBuf,
    code_view: Entity<CodeView>,
    recent_files: Vec<PathBuf>,
  ) -> Self {
    let kinds = PaneContentKind::offered(jc_core::flavor::Flavor::current());
    let pane_count = kinds.len();

    let mut labels: Vec<String> = kinds.iter().map(|k| k.label().to_string()).collect();

    let (files, modified_files) = list_project_files_and_modified(&project_path);

    // Map recent_files (absolute paths) to indices in the files list (offset by pane_count).
    let recent_indices: Vec<usize> = recent_files
      .iter()
      .filter_map(|abs_path| {
        let rel = abs_path.strip_prefix(&project_path).ok()?;
        let rel_str = rel.to_str()?;
        files.iter().position(|f| f == rel_str).map(|i| i + pane_count)
      })
      .collect();

    // File labels: prefix each file with `/`.
    labels.extend(files.iter().map(|f| format!("/{f}")));

    Self {
      labels,
      pane_count,
      kinds,
      code_view,
      project_path,
      modified_files,
      recent_indices,
      result: None,
    }
  }

  pub fn result(&self) -> Option<&OpenPickerResult> {
    self.result.as_ref()
  }
}

impl PickerDelegate for OpenPickerDelegate {
  fn items(&self) -> &[String] {
    &self.labels
  }

  fn confirm(&mut self, index: usize, window: &mut Window, cx: &mut Context<PickerState<Self>>) {
    if index < self.pane_count {
      self.result = Some(OpenPickerResult::SwitchPane(self.kinds[index]));
    } else {
      // File path: strip the leading `/` prefix from the label.
      let rel_path = &self.labels[index][1..];
      let full_path = self.project_path.join(rel_path);
      self.code_view.update(cx, |v, cx| v.open_file(full_path, window, cx));
      self.result = Some(OpenPickerResult::OpenFile);
    }
  }

  fn filter(&self, query_lower: &[char]) -> Vec<FilteredItem> {
    let mut result = Vec::new();
    for (index, item) in self.labels.iter().enumerate() {
      if let Some(score) = fuzzy_match(query_lower, item) {
        let boost = if index < self.pane_count {
          // Pane items get a boost so they rank above files on short queries.
          500
        } else {
          // Recency boost for files.
          self
            .recent_indices
            .iter()
            .position(|&ri| ri == index)
            .map(|pos| 1000_i64 - pos as i64)
            .unwrap_or(0)
        };
        result.push(FilteredItem { index, score: score + boost });
      }
    }
    result
  }

  fn render_item(&self, index: usize, selected: bool, cx: &App) -> Div {
    let theme = cx.theme();
    let label = &self.labels[index];

    let row = div().px_2().py(px(3.0)).text_sm().font_family("Lilex").flex().items_center().gap_1();
    let row = if selected { row.bg(theme.accent).text_color(theme.accent_foreground) } else { row };

    if index < self.pane_count {
      // Pane item: just the label text.
      row.child(div().text_xs().w(px(10.0))).child(label.clone())
    } else {
      // File item: show M/R markers.
      let rel_path = &label[1..]; // strip leading `/`
      let is_modified = self.modified_files.contains(rel_path);
      let is_recent = self.recent_indices.contains(&index);

      let marker = if is_modified {
        let color = if selected { theme.accent_foreground } else { theme.yellow };
        Some(("M", color))
      } else if is_recent {
        let color = if selected { theme.accent_foreground } else { theme.blue };
        Some(("R", color))
      } else {
        None
      };

      if let Some((text, color)) = marker {
        row
          .child(div().text_xs().text_color(color).font_weight(FontWeight::BOLD).child(text))
          .child(label.clone())
      } else {
        row.child(div().text_xs().w(px(10.0))).child(label.clone())
      }
    }
  }
}

// ---------------------------------------------------------------------------
// TodoHeaderPickerDelegate
// ---------------------------------------------------------------------------

pub struct TodoHeaderPickerDelegate {
  labels: Vec<String>,
  outline: Vec<OutlineItem>,
  todo_view: Entity<TodoView>,
}

impl TodoHeaderPickerDelegate {
  pub fn new(todo_view: Entity<TodoView>, cx: &App) -> Self {
    let text = todo_view.read(cx).editor_text(cx);
    let outline = compute_outline(&text, Language::Markdown);
    let labels = outline_labels(&outline);
    Self { labels, outline, todo_view }
  }
}

impl PickerDelegate for TodoHeaderPickerDelegate {
  fn items(&self) -> &[String] {
    &self.labels
  }

  fn confirm(&mut self, index: usize, window: &mut Window, cx: &mut Context<PickerState<Self>>) {
    let line = self.outline[index].line;
    self.todo_view.update(cx, |v, cx| v.scroll_to_line(line, window, cx));
  }

  fn filter(&self, query_lower: &[char]) -> Vec<FilteredItem> {
    hierarchy_preserving_filter(&self.outline, &self.labels, query_lower)
  }
}

// ---------------------------------------------------------------------------
// CodeSymbolPickerDelegate
// ---------------------------------------------------------------------------

pub struct CodeSymbolPickerDelegate {
  labels: Vec<String>,
  outline: Vec<OutlineItem>,
  code_view: Entity<CodeView>,
}

impl CodeSymbolPickerDelegate {
  pub fn new(code_view: Entity<CodeView>, cx: &App) -> Self {
    let text = code_view.read(cx).editor_text(cx);
    let language = code_view.read(cx).current_language();
    let outline = compute_outline(&text, language);
    let labels = outline_labels(&outline);
    Self { labels, outline, code_view }
  }
}

impl PickerDelegate for CodeSymbolPickerDelegate {
  fn items(&self) -> &[String] {
    &self.labels
  }

  fn confirm(&mut self, index: usize, window: &mut Window, cx: &mut Context<PickerState<Self>>) {
    let line = self.outline[index].line;
    self.code_view.update(cx, |v, cx| v.scroll_to_line(line, window, cx));
  }

  fn filter(&self, query_lower: &[char]) -> Vec<FilteredItem> {
    hierarchy_preserving_filter(&self.outline, &self.labels, query_lower)
  }

  fn render_item(&self, index: usize, selected: bool, cx: &App) -> Div {
    let theme = cx.theme();
    let item = &self.outline[index];
    let indent = "  ".repeat(item.depth);

    let row = div().px_2().py(px(3.0)).text_sm().flex().items_center().font_family("Lilex");
    let row = if selected { row.bg(theme.accent).text_color(theme.accent_foreground) } else { row };

    let keyword_color =
      if selected { None } else { theme.highlight_theme.style("keyword").and_then(|s| s.color) };
    let function_color =
      if selected { None } else { theme.highlight_theme.style("function").and_then(|s| s.color) };

    if item.context.is_empty() {
      let name_el = div().child(item.name.clone());
      let name_el =
        if let Some(color) = function_color { name_el.text_color(color) } else { name_el };
      row.child(indent).child(name_el)
    } else {
      let ctx_el = div().child(format!("{} ", item.context));
      let ctx_el = if let Some(color) = keyword_color { ctx_el.text_color(color) } else { ctx_el };
      let name_el = div().child(item.name.clone());
      let name_el =
        if let Some(color) = function_color { name_el.text_color(color) } else { name_el };
      row.child(indent).child(ctx_el).child(name_el)
    }
  }
}

fn outline_labels(outline: &[OutlineItem]) -> Vec<String> {
  outline
    .iter()
    .map(|item| {
      let indent = "  ".repeat(item.depth);
      format!("{indent}{}", item.label)
    })
    .collect()
}

// ---------------------------------------------------------------------------
// Hierarchy-preserving filter
// ---------------------------------------------------------------------------

/// Filters outline items while preserving ancestor context.
/// When an item matches, all its ancestors (by depth/range containment) are
/// also included so the user sees where the match lives in the hierarchy.
fn hierarchy_preserving_filter(
  outline: &[OutlineItem],
  labels: &[String],
  query_lower: &[char],
) -> Vec<FilteredItem> {
  if query_lower.is_empty() {
    return (0..labels.len()).map(|i| FilteredItem { index: i, score: 0 }).collect();
  }

  // First pass: score each item against query (match on name, not indented label).
  let scores: Vec<Option<i64>> =
    outline.iter().map(|item| fuzzy_match(query_lower, &item.name)).collect();

  // Mark items that matched, then walk parent chains to include ancestors.
  let mut included = vec![false; outline.len()];
  for (i, s) in scores.iter().enumerate() {
    if s.is_some() {
      included[i] = true;
      let mut ancestor = outline[i].parent;
      while let Some(idx) = ancestor {
        if included[idx] {
          break; // ancestors already marked
        }
        included[idx] = true;
        ancestor = outline[idx].parent;
      }
    }
  }

  // Build result preserving original order. Ancestors get score 0 (sort-neutral),
  // matched items keep their score.
  let mut result = Vec::new();
  for (i, inc) in included.iter().enumerate() {
    if *inc {
      result.push(FilteredItem { index: i, score: scores[i].unwrap_or(0) });
    }
  }

  result
}

// ---------------------------------------------------------------------------
// File listing via git index
// ---------------------------------------------------------------------------

/// List tracked files and modified files from a single repo open.
fn list_project_files_and_modified(path: &Path) -> (Vec<String>, HashSet<String>) {
  let Ok(repo) = git2::Repository::open(path) else {
    return (Vec::new(), HashSet::new());
  };

  let mut files: Vec<String> = repo
    .index()
    .ok()
    .map(|index| {
      index.iter().filter_map(|entry| String::from_utf8(entry.path.clone()).ok()).collect()
    })
    .unwrap_or_default();

  let mut opts = git2::StatusOptions::default();
  opts.include_untracked(true).recurse_untracked_dirs(true);

  let modified: HashSet<String> = repo
    .statuses(Some(&mut opts))
    .ok()
    .map(|statuses| {
      statuses
        .iter()
        .filter_map(|entry| {
          let status = entry.status();
          let dominated_by_clean =
            status.is_empty() || status == git2::Status::IGNORED || status == git2::Status::CURRENT;
          if dominated_by_clean {
            return None;
          }
          entry.path().map(|p| p.to_string())
        })
        .collect()
    })
    .unwrap_or_default();

  // Add untracked (new) files to the file list so they appear in the picker.
  let tracked: HashSet<String> = files.iter().cloned().collect();
  for path in &modified {
    if !tracked.contains(path) {
      files.push(path.clone());
    }
  }

  (files, modified)
}

// ---------------------------------------------------------------------------
// SessionPickerDelegate
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct SessionPickerEntry {
  kind: SessionPickerEntryKind,
  project_index: usize,
  project_name: String,
  label: String,
  /// Where this row's TODO.md heading lives. This, not the label, is what
  /// actions carry back to the workspace (see `jc_core::todo::SessionKey`).
  /// `None` for an `EmptyProject` row, which names no heading.
  key: Option<SessionKey>,
  /// The session's state mark (Cira PLAN TMUX-06); `None` for rows that are
  /// not running sessions.
  marker: Option<Marker>,
  /// The open Cira blocks the row's session holds (`4 blocks`; for a project
  /// with no sessions, the project's), empty when none.
  blocks: String,
  /// The session's mode warning from Cira (`bypass (drift)`), else empty.
  mode: &'static str,
  /// Unix timestamp of the last TODO submit (from `> last=`). `0` if unknown.
  last_active: u64,
}

#[derive(Clone)]
enum SessionPickerEntryKind {
  /// An adopted session — stores its SessionId.
  Session(SessionId),
  /// A TODO.md session with no running terminal. Its heading address is the
  /// entry's `key`, which for a legacy unbound heading is not an id.
  Unadopted { status: SessionStatus },
  /// A project with no sessions — selecting it will discover-or-create a session.
  EmptyProject,
}

#[derive(Clone)]
pub enum SessionPickerResult {
  /// Switch to an existing session: (project_index, session_id).
  Session(usize, SessionId),
  /// Adopt a TODO.md session that isn't running yet: (project_index, heading
  /// address).
  Adopt(usize, SessionKey),
  /// Initialize a project that has no sessions yet: project_index.
  InitProject(usize),
  /// Toggle disabled state on a session: (project_index, heading address).
  ToggleDisabled(usize, SessionKey),
}

pub struct SessionPickerDelegate {
  /// Labels used for fuzzy filtering (format: "project / label").
  labels: Vec<String>,
  entries: Vec<SessionPickerEntry>,
  active_entry: Option<usize>,
  /// Stores the last confirmed or deleted entry for the workspace to read.
  result: Option<SessionPickerResult>,
}

impl SessionPickerDelegate {
  pub fn new(
    projects: &[ProjectState],
    active_project_index: usize,
    todo_documents: &[&TodoDocument],
    status: Option<&cira::Status>,
    cx: &App,
  ) -> Self {
    let mut entries = Vec::new();
    let mut active_entry = None;
    let flavor = jc_core::flavor::Flavor::current();

    for (pi, project) in projects.iter().enumerate() {
      let has_adoptable = todo_documents.get(pi).is_some_and(|d| !d.sessions.is_empty());
      if project.sessions.is_empty() && !has_adoptable {
        entries.push(SessionPickerEntry {
          kind: SessionPickerEntryKind::EmptyProject,
          project_index: pi,
          project_name: project.name.clone(),
          label: String::new(),
          key: None,
          marker: None,
          blocks: cira::blocks_label(project.open_blocks()),
          mode: "",
          last_active: 0,
        });
        continue;
      }

      // Adopted sessions.
      for (&id, session) in &project.sessions {
        let is_active = pi == active_project_index && project.active_session == Some(id);
        if is_active {
          active_entry = Some(entries.len());
        }
        let last_active = todo_documents
          .get(pi)
          .and_then(|d| d.session_by_id(&session.key))
          .and_then(|ts| ts.last_active)
          .unwrap_or(0);
        entries.push(SessionPickerEntry {
          kind: SessionPickerEntryKind::Session(id),
          project_index: pi,
          project_name: project.name.clone(),
          label: session.label.clone(),
          // A running session's heading id is a true address; one still
          // starting has no heading yet.
          key: (!session.key.is_empty()).then(|| SessionKey::Id(session.key.clone())),
          // The session on screen is the one you're looking at: only `!`
          // (a dialog, an API error), which needs you seen or not, marks it. jc's marker is
          // "Claude printed something since this session was last on screen"
          // (shown as finished, `*`); jcc's comes from Cira's session state.
          marker: match flavor {
            jc_core::flavor::Flavor::Jc => (!is_active
              && session.claude_terminal.read(cx).has_unseen_output())
            .then_some(Marker::Finished),
            jc_core::flavor::Flavor::Jcc => {
              session.marker(last_active).filter(|m| !is_active || *m == Marker::Dialog)
            }
          },
          blocks: cira::blocks_label(session.open_blocks()),
          mode: session.cira_session.as_ref().map_or("", mode_badge),
          last_active,
        });
      }

      // TODO.md sessions with no running terminal (see `ProjectState::is_adopted`).
      if let Some(doc) = todo_documents.get(pi) {
        for (index, todo_session) in doc.sessions.iter().enumerate() {
          if project.is_adopted(&todo_session.id) {
            continue;
          }
          entries.push(SessionPickerEntry {
            kind: SessionPickerEntryKind::Unadopted { status: todo_session.status },
            project_index: pi,
            project_name: project.name.clone(),
            label: todo_session.label.clone(),
            // An unbound heading has no id to key on; `index` is its address,
            // re-verified against the live document at write time.
            key: Some(todo_session.key(index)),
            marker: None,
            blocks: cira::blocks_label(
              status.and_then(|s| s.session(&todo_session.id)).map_or(0, |s| s.open.blocks),
            ),
            mode: "",
            last_active: todo_session.last_active.unwrap_or(0),
          });
        }
      }
    }

    let mut indices: Vec<usize> = (0..entries.len()).collect();
    indices.sort_by_key(|&i| {
      let e = &entries[i];
      let row = match &e.kind {
        SessionPickerEntryKind::Session(_) => Row::Session(e.marker),
        SessionPickerEntryKind::Unadopted { .. } => Row::Unadopted,
        SessionPickerEntryKind::EmptyProject => Row::EmptyProject,
      };
      let is_this = e.project_index == active_project_index;
      (sort_rank(row, is_this, active_entry == Some(i)), std::cmp::Reverse(e.last_active))
    });

    let sorted_entries: Vec<_> = indices.iter().map(|&i| entries[i].clone()).collect();
    // Recompute active_entry position after sort.
    let active_entry = active_entry.and_then(|old| indices.iter().position(|&i| i == old));

    // Build fuzzy-filterable labels.
    let labels: Vec<String> = sorted_entries
      .iter()
      .map(|e| match &e.kind {
        SessionPickerEntryKind::Session(_) | SessionPickerEntryKind::Unadopted { .. } => {
          format!("{} / {}", e.project_name, e.label)
        }
        SessionPickerEntryKind::EmptyProject => e.project_name.clone(),
      })
      .collect();

    Self { labels, entries: sorted_entries, active_entry, result: None }
  }

  pub fn confirmed_entry(&self) -> Option<SessionPickerResult> {
    self.result.clone()
  }
}

impl PickerDelegate for SessionPickerDelegate {
  fn items(&self) -> &[String] {
    &self.labels
  }

  fn confirm(&mut self, index: usize, _window: &mut Window, _cx: &mut Context<PickerState<Self>>) {
    let e = &self.entries[index];
    self.result = match &e.kind {
      SessionPickerEntryKind::Session(id) => {
        Some(SessionPickerResult::Session(e.project_index, *id))
      }
      // `key` is `Some` for every row but `EmptyProject`, so this arm always
      // yields one; matching rather than unwrapping keeps that structural.
      SessionPickerEntryKind::Unadopted { .. } => {
        e.key.clone().map(|key| SessionPickerResult::Adopt(e.project_index, key))
      }
      SessionPickerEntryKind::EmptyProject => {
        Some(SessionPickerResult::InitProject(e.project_index))
      }
    };
  }

  fn delete(&mut self, index: usize, _window: &mut Window, cx: &mut Context<PickerState<Self>>) {
    let e = &self.entries[index];
    match &e.kind {
      SessionPickerEntryKind::Session(_) | SessionPickerEntryKind::Unadopted { .. } => {
        let Some(key) = e.key.clone() else { return };
        self.result = Some(SessionPickerResult::ToggleDisabled(e.project_index, key));
        cx.emit(PickerEvent::Confirmed);
      }
      _ => {}
    }
  }

  fn render_item(&self, index: usize, selected: bool, cx: &App) -> Div {
    let theme = cx.theme();
    let entry = &self.entries[index];
    let is_active = self.active_entry == Some(index);

    let row = div().px_2().py(px(3.0)).text_sm().font_family("Lilex").flex().items_center().gap_1();
    let row = if selected { row.bg(theme.accent).text_color(theme.accent_foreground) } else { row };

    let marker = match (&entry.kind, entry.marker) {
      (SessionPickerEntryKind::EmptyProject, _) => {
        let color = if selected { theme.accent_foreground } else { theme.blue };
        picker_marker_base().text_color(color).child("+")
      }
      (SessionPickerEntryKind::Unadopted { status: SessionStatus::Disabled, .. }, _) => {
        let color = if selected { theme.accent_foreground } else { theme.muted_foreground };
        picker_marker_base().text_color(color).child(UNADOPTED_GLYPH)
      }
      (SessionPickerEntryKind::Unadopted { .. }, _) => {
        let color = if selected { theme.accent_foreground } else { theme.yellow };
        picker_marker_base().text_color(color).child(UNADOPTED_GLYPH)
      }
      (SessionPickerEntryKind::Session(_), Some(marker)) => {
        let color =
          if selected { theme.accent_foreground } else { marker_tone(marker).color(theme) };
        let base = picker_marker_base().text_color(color);
        let base = if marker == Marker::Dialog { base.font_weight(FontWeight::BOLD) } else { base };
        base.child(marker.glyph())
      }
      (SessionPickerEntryKind::Session(_), None) if is_active => {
        let color = if selected { theme.accent_foreground } else { theme.green };
        picker_marker_base().text_color(color).child(">")
      }
      (SessionPickerEntryKind::Session(_), None) => picker_marker_base(),
    };

    let main_text = match &entry.kind {
      SessionPickerEntryKind::Session(_) | SessionPickerEntryKind::Unadopted { .. } => {
        format!("{} / {}", entry.project_name, entry.label)
      }
      SessionPickerEntryKind::EmptyProject => entry.project_name.clone(),
    };

    let muted_color = if selected { theme.accent_foreground } else { theme.muted_foreground };
    let state = match &entry.kind {
      SessionPickerEntryKind::EmptyProject => "(no sessions)",
      SessionPickerEntryKind::Unadopted { status: SessionStatus::Disabled, .. } => "(disabled)",
      SessionPickerEntryKind::Unadopted { .. } => "(adopt)",
      _ => "",
    };
    let right = [entry.mode, entry.blocks.as_str(), state]
      .into_iter()
      .filter(|part| !part.is_empty())
      .collect::<Vec<_>>()
      .join("  ");
    let right_el = div().ml_auto().text_xs().text_color(muted_color).child(right);

    row.child(marker).child(main_text).child(right_el)
  }

  fn render_footer(&self, cx: &App) -> Option<Div> {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    Some(
      div()
        .px_2()
        .py_1()
        .flex()
        .flex_wrap()
        .gap_x_3()
        .gap_y_0p5()
        .text_xs()
        .text_color(muted)
        .children(match jc_core::flavor::Flavor::current() {
          jc_core::flavor::Flavor::Jc => vec![legend_item("*", theme.red, "activity", muted)],
          jc_core::flavor::Flavor::Jcc => {
            let mark =
              |m: Marker, label| legend_item(m.glyph(), marker_tone(m).color(theme), label, muted);
            vec![
              mark(Marker::Dialog, "permission or error"),
              mark(Marker::Finished, "finished"),
              mark(Marker::Waiting, "agents"),
              mark(Marker::Gone, "gone"),
            ]
          }
        })
        .children([
          legend_item(">", theme.green, "active", muted),
          legend_item(UNADOPTED_GLYPH, theme.yellow, "adopt", muted),
          legend_item(UNADOPTED_GLYPH, theme.muted_foreground, "disabled", muted),
          legend_item("+", theme.blue, "new", muted),
          div().child("Cmd-Shift-Bksp: toggle disable"),
        ]),
    )
  }
}

/// A running session's mode as the picker shows it: only a drift (bypass Cira
/// did not ask for) when its hooks report one. The mode Cira keeps it in is
/// the Claude pane's to show (Cira PLAN TMUX-20).
fn mode_badge(session: &cira::Session) -> &'static str {
  if session.drift { "bypass (drift)" } else { "" }
}

/// How a session's mark is coloured, in the row and in the legend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
  /// Red: it wants you.
  Alert,
  /// Green, as `>` (active): it is working, so it must never read as gone.
  Alive,
  /// Muted: nothing is running.
  Muted,
}

impl Tone {
  fn color(self, theme: &gpui_component::Theme) -> Hsla {
    match self {
      Tone::Alert => theme.red,
      Tone::Alive => theme.green,
      Tone::Muted => theme.muted_foreground,
    }
  }
}

fn marker_tone(marker: Marker) -> Tone {
  match marker {
    Marker::Dialog | Marker::Finished => Tone::Alert,
    Marker::Waiting => Tone::Alive,
    Marker::Gone => Tone::Muted,
  }
}

/// What a session-picker row is, for [`sort_rank`].
#[derive(Clone, Copy)]
enum Row {
  Session(Option<Marker>),
  Unadopted,
  EmptyProject,
}

/// A session-picker row's place (lower is higher), before `> last=`
/// descending:
///   - a session showing a permission dialog or stopped on an API error, any
///     project (it is waiting on you);
///   - this project's sessions, then other projects': each finished-since-seen
///     first ("where did the work move while I was elsewhere" is mostly a
///     cross-project question);
///   - sessions in TODO.md that are not running, this project's first;
///   - empty projects;
///   - the active session, always last: you are already there.
///
/// A waiting session (`…`, its sub-agents still running) and a gone one (`x`)
/// rank as an unmarked session: their colour tells them apart, not their place.
fn sort_rank(row: Row, is_this: bool, is_active: bool) -> (u8, u8) {
  let other = u8::from(!is_this);
  match row {
    _ if is_active => (5, 0),
    Row::Session(Some(Marker::Dialog)) => (0, 0),
    Row::Session(marker) => (1 + other, u8::from(marker != Some(Marker::Finished))),
    Row::Unadopted => (3, other),
    Row::EmptyProject => (4, 0),
  }
}

// ---------------------------------------------------------------------------
// ProjectActionsPickerDelegate
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub enum ProjectActionsResult {
  AdoptTodoSession(usize, SessionKey), // pi, heading address
  CreateNew,
  AdoptJsonlSession(String, String), // uuid, summary
  /// Ask Cira to run the active session in the other mode (Cira Q-155).
  ToggleDangerous,
  /// Attach the active session's Claude pane again.
  AttachAgain,
  /// Ask Cira to start the active session's gone job again (Cira PLAN TMUX-16).
  StartAgain,
}

enum ProjectActionsEntry {
  /// A TODO.md session that isn't currently running. `label` is for display
  /// only; `key` is the address (see `jc_core::todo::SessionKey`).
  Dormant {
    key: SessionKey,
    label: String,
  },
  NewSession,
  /// The active session's mode, changed through Cira: `to` is the new one.
  Mode {
    to: bool,
  },
  AttachAgain,
  StartAgain,
  /// A JSONL session not referenced in TODO.md.
  Unattached {
    uuid: String,
    summary: String,
  },
}

pub struct ProjectActionsPickerDelegate {
  labels: Vec<String>,
  entries: Vec<ProjectActionsEntry>,
  active_project_index: usize,
  result: Option<ProjectActionsResult>,
}

impl ProjectActionsPickerDelegate {
  pub fn new(
    projects: &[ProjectState],
    active_project_index: usize,
    todo_documents: &[&TodoDocument],
    project_path: &Path,
  ) -> Self {
    use std::collections::HashSet;

    let mut labels = Vec::new();
    let mut entries = Vec::new();

    // 1. Dormant sessions: in TODO.md but not currently running, sorted by recency.
    {
      let project = &projects[active_project_index];
      let mut dormant: Vec<(SessionKey, String, u64)> = Vec::new();
      if let Some(doc) = todo_documents.get(active_project_index) {
        for (index, ts) in doc.sessions.iter().enumerate() {
          if !project.is_adopted(&ts.id) {
            dormant.push((ts.key(index), ts.label.clone(), ts.last_active.unwrap_or(0)));
          }
        }
      }
      // Most recent first.
      dormant.sort_by_key(|b| std::cmp::Reverse(b.2));
      for (key, label, _) in dormant {
        labels.push(format!("* {}", label));
        entries.push(ProjectActionsEntry::Dormant { key, label });
      }
    }

    // 2. New session.
    labels.push("+ New session".to_string());
    entries.push(ProjectActionsEntry::NewSession);

    // 3. The active session's mode (Cira owns it, Q-155) and its pane.
    if let Some(session) = projects[active_project_index].active_session() {
      if let Some(dangerous) = session.dangerous() {
        let to = !dangerous;
        labels.push(format!("! {}", mode_action(to)));
        entries.push(ProjectActionsEntry::Mode { to });
      }
      if session.cira.is_some() {
        labels.push("> Attach this session".to_string());
        entries.push(ProjectActionsEntry::AttachAgain);
      }
      if jc_core::lifecycle::can_start_again(session.cira_session.as_ref()) {
        labels.push("> Start this session again".to_string());
        entries.push(ProjectActionsEntry::StartAgain);
      }
    }

    // 4. Unattached JSONL sessions for current project (not in TODO.md). A
    //    project's transcripts live in its root bucket plus any git-worktree
    //    buckets (each transcript in exactly one bucket), so scan them all.
    {
      // A transcript is known when a heading names it (`> uuid=`), a running
      // session is on it (its uuid after a `/clear`) or is being started on it,
      // or Cira lists a session on it: by its uuid, or by a job short id it
      // starts with (a background session's first uuid does).
      // The other app's headings are in a file this app never reads: a
      // conversation jc runs is caught when jcc adopts it
      // (`claude::conversation_running`), and one jcc's background jobs run
      // is left out below.
      let doc = todo_documents.get(active_project_index);
      let ids: HashSet<&str> =
        doc.map(|doc| doc.sessions.iter().map(|s| s.id.as_str()).collect()).unwrap_or_default();
      let running: HashSet<&str> = projects[active_project_index]
        .sessions
        .values()
        .flat_map(|s| [Some(s.uuid.as_str()), s.adopting.as_deref()])
        .flatten()
        .collect();
      let cira_known = &projects[active_project_index].cira_known;
      // A conversation a background job runs is Cira's (jcc's): jc resuming it
      // too would run it twice.
      let background = crate::views::project_state::home_dir()
        .map(|home| jc_core::claude::background_conversations(&home.join(".claude/jobs")))
        .unwrap_or_default();
      let known = |uuid: &str| {
        ids.contains(uuid)
          || background.contains(uuid)
          || running.contains(uuid)
          || cira_known.contains(uuid)
          || jc_core::background::short_of(uuid).is_some_and(|short| cira_known.contains(short))
      };

      let mut discovered: Vec<(String, String, std::time::SystemTime)> = Vec::new();
      for session_dir in ProjectState::session_dirs(project_path).unwrap_or_default() {
        let Ok(read_dir) = std::fs::read_dir(&session_dir) else { continue };
        for entry in read_dir.flatten() {
          let path = entry.path();
          if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
          }
          let Some(uuid) = path.file_stem().and_then(|s| s.to_str()) else { continue };
          if known(uuid) {
            continue;
          }
          let mtime =
            entry.metadata().ok().and_then(|m| m.modified().ok()).unwrap_or(std::time::UNIX_EPOCH);
          let summary = extract_first_user_summary(&path)
            .unwrap_or_else(|| uuid.get(..8).unwrap_or(uuid).to_string());
          discovered.push((uuid.to_string(), summary, mtime));
        }
      }

      // Sort newest first.
      discovered.sort_by_key(|b| std::cmp::Reverse(b.2));

      for (uuid, summary, mtime) in discovered {
        let age = format_relative_time(mtime);
        let label_text = format!("~ {summary} ({age})");
        labels.push(label_text);
        entries.push(ProjectActionsEntry::Unattached { uuid, summary });
      }
    }

    Self { labels, entries, active_project_index, result: None }
  }

  pub fn result(&self) -> Option<ProjectActionsResult> {
    self.result.clone()
  }
}

impl PickerDelegate for ProjectActionsPickerDelegate {
  fn items(&self) -> &[String] {
    &self.labels
  }

  fn confirm(&mut self, index: usize, _window: &mut Window, _cx: &mut Context<PickerState<Self>>) {
    let entry = &self.entries[index];
    self.result = Some(match entry {
      ProjectActionsEntry::Dormant { key, .. } => {
        ProjectActionsResult::AdoptTodoSession(self.active_project_index, key.clone())
      }
      ProjectActionsEntry::NewSession => ProjectActionsResult::CreateNew,
      ProjectActionsEntry::Mode { .. } => ProjectActionsResult::ToggleDangerous,
      ProjectActionsEntry::AttachAgain => ProjectActionsResult::AttachAgain,
      ProjectActionsEntry::StartAgain => ProjectActionsResult::StartAgain,
      ProjectActionsEntry::Unattached { uuid, summary } => {
        ProjectActionsResult::AdoptJsonlSession(uuid.clone(), summary.clone())
      }
    });
  }

  fn render_item(&self, index: usize, selected: bool, cx: &App) -> Div {
    let theme = cx.theme();
    let row = div().px_2().py(px(3.0)).text_sm().font_family("Lilex").flex().items_center().gap_1();
    let row = if selected { row.bg(theme.accent).text_color(theme.accent_foreground) } else { row };

    match &self.entries[index] {
      ProjectActionsEntry::Dormant { label, .. } => {
        let marker_color = if selected { theme.accent_foreground } else { theme.cyan };
        let marker = picker_marker_base().text_color(marker_color).child("*");
        row.child(marker).child(label.clone())
      }
      ProjectActionsEntry::NewSession => {
        let marker_color = if selected { theme.accent_foreground } else { theme.green };
        let marker = picker_marker_base().text_color(marker_color).child("+");
        row.child(marker).child("New session".to_string())
      }
      ProjectActionsEntry::Mode { to } => {
        let marker_color = if selected { theme.accent_foreground } else { theme.red };
        let marker = picker_marker_base().text_color(marker_color).child("!");
        row.child(marker).child(mode_action(*to))
      }
      ProjectActionsEntry::AttachAgain => {
        let marker_color = if selected { theme.accent_foreground } else { theme.green };
        let marker = picker_marker_base().text_color(marker_color).child(">");
        row.child(marker).child("Attach this session".to_string())
      }
      ProjectActionsEntry::StartAgain => {
        let marker_color = if selected { theme.accent_foreground } else { theme.green };
        let marker = picker_marker_base().text_color(marker_color).child(">");
        row.child(marker).child("Start this session again".to_string())
      }
      ProjectActionsEntry::Unattached { summary, .. } => {
        let marker_color = if selected { theme.accent_foreground } else { theme.yellow };
        let marker = picker_marker_base().text_color(marker_color).child("~");
        row.child(marker).child(summary.clone())
      }
    }
  }

  fn render_footer(&self, cx: &App) -> Option<Div> {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    Some(
      div()
        .px_2()
        .py_1()
        .flex()
        .flex_wrap()
        .gap_x_3()
        .gap_y_0p5()
        .text_xs()
        .text_color(muted)
        .children([
          legend_item("*", theme.cyan, "dormant", muted),
          legend_item("+", theme.green, "new", muted),
          legend_item("~", theme.yellow, "unattached", muted),
        ]),
    )
  }
}

/// The palette's mode action, naming the mode it asks for.
fn mode_action(to: bool) -> String {
  if to {
    "Make this session dangerous (--dangerously-skip-permissions)".to_string()
  } else {
    "Make this session auto".to_string()
  }
}

// ---------------------------------------------------------------------------
// LineSearchPickerDelegate
// ---------------------------------------------------------------------------

type ScrollCallback = Box<dyn Fn(u32, &mut Window, &mut App)>;

struct LineEntry {
  /// 1-based line number.
  line_number: u32,
  /// Byte offset of the line start in the original text.
  byte_start: usize,
  /// The line content (without trailing newline).
  content: String,
}

pub struct LineSearchPickerDelegate {
  labels: Vec<String>,
  entries: Vec<LineEntry>,
  /// Syntax highlighter with the parsed tree — styles are queried on demand in render_item.
  highlighter: SyntaxHighlighter,
  scroll_to_line: ScrollCallback,
}

impl LineSearchPickerDelegate {
  pub fn for_view<V: super::LineSearchable>(view: &Entity<V>, cx: &App) -> Self {
    let text = view.read(cx).editor_text(cx);
    let language = view.read(cx).language_name().name();
    let entity = view.clone();
    let callback: ScrollCallback = Box::new(move |line, window, cx| {
      entity.update(cx, |v, cx| v.scroll_to_line(line, window, cx));
    });

    let rope = Rope::from(text.as_str());
    let mut highlighter = SyntaxHighlighter::new(language);
    highlighter.update(None, &rope);

    let mut entries = Vec::new();
    let mut labels = Vec::new();
    let mut byte_offset: usize = 0;

    for (i, line) in text.split('\n').enumerate() {
      let line_number = (i as u32) + 1;
      let line_byte_start = byte_offset;

      // Skip empty/whitespace-only lines.
      if !line.trim().is_empty() {
        labels.push(format!("{line_number}: {line}"));
        entries.push(LineEntry {
          line_number,
          byte_start: line_byte_start,
          content: line.to_string(),
        });
      }

      // +1 for the '\n' separator (or end of string).
      byte_offset += line.len() + 1;
    }

    Self { labels, entries, highlighter, scroll_to_line: callback }
  }
}

impl PickerDelegate for LineSearchPickerDelegate {
  fn items(&self) -> &[String] {
    &self.labels
  }

  fn confirm(&mut self, index: usize, window: &mut Window, cx: &mut Context<PickerState<Self>>) {
    let line = self.entries[index].line_number;
    // line_number is 1-based; scroll_to_line expects 0-based line index.
    let line_0 = line.saturating_sub(1);
    (self.scroll_to_line)(line_0, window, cx);
  }

  fn render_item(&self, index: usize, selected: bool, cx: &App) -> Div {
    let theme = cx.theme();
    let entry = &self.entries[index];

    let row = div().px_2().py(px(3.0)).text_sm().font_family("Lilex").flex().items_center();
    let row = if selected { row.bg(theme.accent).text_color(theme.accent_foreground) } else { row };

    // Line number in muted/comment color.
    let line_num_color = if selected {
      theme.accent_foreground
    } else {
      theme.highlight_theme.style("comment").and_then(|s| s.color).unwrap_or(theme.muted_foreground)
    };
    let line_num =
      div().text_xs().text_color(line_num_color).mr_1().child(format!("{}:", entry.line_number));

    // Build syntax-highlighted line content using StyledText (computed lazily per visible item).
    let line_text: SharedString = entry.content.clone().into();
    let styled = if selected {
      // When selected, use accent foreground — no syntax colors.
      StyledText::new(line_text)
    } else {
      let byte_end = entry.byte_start + entry.content.len();
      let raw_styles =
        self.highlighter.styles(&(entry.byte_start..byte_end), &theme.highlight_theme);
      let styles: Vec<(Range<usize>, HighlightStyle)> = raw_styles
        .into_iter()
        .filter_map(|(r, s)| {
          let start = r.start.saturating_sub(entry.byte_start);
          let end = r.end.saturating_sub(entry.byte_start).min(entry.content.len());
          if start < end { Some((start..end, s)) } else { None }
        })
        .collect();
      let default_style = TextStyle {
        font_family: "Lilex".into(),
        font_size: theme.font_size.into(),
        color: theme.foreground,
        ..Default::default()
      };
      StyledText::new(line_text).with_default_highlights(&default_style, styles)
    };

    row.child(line_num).child(styled)
  }
}

// ---------------------------------------------------------------------------

/// Extract a short summary from a JSONL file (first informative user message).
fn extract_first_user_summary(path: &Path) -> Option<String> {
  use std::io::{BufRead, BufReader};

  let file = std::fs::File::open(path).ok()?;
  let reader = BufReader::new(file);

  for line in reader.lines().take(200) {
    let line = line.ok()?;
    if !line.contains("\"user\"") {
      continue;
    }
    let entry: serde_json::Value = serde_json::from_str(&line).ok()?;
    if entry.get("type").and_then(|t| t.as_str()) != Some("user") {
      continue;
    }
    let msg = entry.get("message")?;
    if msg.get("role").and_then(|r| r.as_str()) != Some("user") {
      continue;
    }
    let text = match msg.get("content")? {
      serde_json::Value::String(s) => s.clone(),
      serde_json::Value::Array(arr) => arr
        .iter()
        .filter_map(|item| {
          let obj = item.as_object()?;
          if obj.get("type")?.as_str()? == "text" {
            obj.get("text")?.as_str().map(String::from)
          } else {
            None
          }
        })
        .collect::<Vec<_>>()
        .join("\n"),
      _ => continue,
    };
    for l in text.lines() {
      let l = l.trim();
      if l.is_empty() || l.starts_with('<') || l.contains("Implement the following plan") {
        continue;
      }
      let l = l.trim_start_matches('#').trim_start();
      if l.is_empty() {
        continue;
      }
      let truncated = if l.len() > 80 {
        format!("{}...", &l[..l.floor_char_boundary(80)])
      } else {
        l.to_string()
      };
      return Some(truncated);
    }
  }
  None
}

fn format_relative_time(time: std::time::SystemTime) -> String {
  let secs = time.elapsed().unwrap_or_default().as_secs();
  match secs {
    0..60 => "just now".to_string(),
    60..3600 => format!("{}m ago", secs / 60),
    3600..86400 => format!("{}h ago", secs / 3600),
    _ => format!("{}d ago", secs / 86400),
  }
}

#[cfg(test)]
mod tests {
  use super::{Row, Tone, UNADOPTED_GLYPH, marker_tone, mode_badge, sort_rank};
  use jc_core::cira::Marker;

  /// Cira PLAN TMUX-20: a dangerous session is not marked so in the picker;
  /// only a drift Cira did not ask for is.
  #[test]
  fn the_picker_names_a_drift_and_not_the_mode() {
    let session = |dangerous: bool, drift: bool| -> jc_core::cira::Session {
      serde_json::from_value(serde_json::json!({
        "id": "s", "state": "idle", "state_since": "2026-11-15T00:00:00Z",
        "dangerous": dangerous, "drift": drift,
      }))
      .unwrap()
    };
    assert_eq!(mode_badge(&session(true, false)), "", "dangerous is the Claude pane's to show");
    assert_eq!(mode_badge(&session(false, false)), "");
    assert_eq!(mode_badge(&session(false, true)), "bypass (drift)");
    assert_eq!(mode_badge(&session(true, true)), "bypass (drift)");
  }

  #[test]
  fn no_running_session_mark_reads_as_a_disabled_one() {
    let all = [Marker::Dialog, Marker::Finished, Marker::Waiting, Marker::Gone];
    for marker in all {
      // A new variant fails to compile here until it joins this match; add it to `all` too.
      match marker {
        Marker::Dialog | Marker::Finished | Marker::Waiting | Marker::Gone => {}
      }
      assert_ne!(marker.glyph(), UNADOPTED_GLYPH, "{marker:?} shares the disabled/adopt mark");
    }
  }

  /// Cira PLAN WEB-63: a session whose sub-agents still run (`…`) is drawn
  /// alive, never in the muted colour of a gone one (`x`).
  #[test]
  fn a_waiting_session_does_not_look_gone() {
    assert_eq!(marker_tone(Marker::Waiting), Tone::Alive);
    assert_ne!(marker_tone(Marker::Waiting), marker_tone(Marker::Gone));
    assert_eq!(marker_tone(Marker::Gone), Tone::Muted);
  }

  #[test]
  fn a_dialog_sorts_first_then_finished_sessions() {
    // (name, row, in this project, active), deliberately in the wrong order.
    let rows = [
      ("active", Row::Session(Some(Marker::Dialog)), true, true),
      ("empty", Row::EmptyProject, false, false),
      ("adopt-other", Row::Unadopted, false, false),
      ("adopt-this", Row::Unadopted, true, false),
      ("other-plain", Row::Session(None), false, false),
      ("other-finished", Row::Session(Some(Marker::Finished)), false, false),
      ("this-gone", Row::Session(Some(Marker::Gone)), true, false),
      ("this-waiting", Row::Session(Some(Marker::Waiting)), true, false),
      ("this-finished", Row::Session(Some(Marker::Finished)), true, false),
      ("other-dialog", Row::Session(Some(Marker::Dialog)), false, false),
    ];
    let mut sorted = rows.to_vec();
    sorted.sort_by_key(|&(_, row, this, active)| sort_rank(row, this, active));
    let names: Vec<_> = sorted.iter().map(|r| r.0).collect();
    assert_eq!(names[..2], ["other-dialog", "this-finished"]);
    assert_eq!(
      names[4..],
      ["other-finished", "other-plain", "adopt-this", "adopt-other", "empty", "active"]
    );
    // Waiting and gone are marks, not priorities: they keep `> last=` order.
    assert_eq!(
      sort_rank(Row::Session(Some(Marker::Waiting)), true, false),
      sort_rank(Row::Session(None), true, false)
    );
    assert_eq!(
      sort_rank(Row::Session(Some(Marker::Gone)), true, false),
      sort_rank(Row::Session(None), true, false)
    );
  }
}
