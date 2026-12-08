use super::{
	utils::key_hold::KeyHold,
	utils::scroll_horizontal::HorizontalScroll,
	utils::scroll_vertical::VerticalScroll, CommandBlocking,
	Direction, DrawableComponent, HorizontalScrollType, ScrollType,
};
use crate::{
	app::Environment,
	components::{CommandInfo, Component, EventState},
	keys::{key_goes_back, key_match, SharedKeyConfig},
	options::SharedOptions,
	queue::{Action, InternalEvent, NeedsUpdate, Queue, ResetItem},
	stage_undo::SharedStageUndo,
	string_utils::tabs_to_spaces,
	string_utils::trim_offset,
	strings, try_or_popup,
	ui::style::SharedTheme,
};
use anyhow::Result;
use asyncgit::{
	hash,
	sync::{self, diff::DiffLinePosition, CommitId, RepoPathRef},
	DiffLine, DiffLineType, FileDiff, InlineHighlight,
};
use bytesize::ByteSize;
use crossterm::event::Event;
use ratatui::{
	layout::Rect,
	symbols,
	text::{Line, Span},
	widgets::{Block, Borders, Paragraph},
	Frame,
};
use std::{borrow::Cow, cell::Cell, cmp, path::Path};

/// Split `raw` (the original `DiffLine::content`, before any tab expansion or
/// scroll trimming) into styled spans using pre-computed word-level highlight
/// byte ranges, then apply `tabs_to_spaces` **per segment** so that
/// tab-expansion never shifts the highlight offsets.
///
/// `scrolled_right` and `pad_width` are applied after reassembly, on the
/// already-segmented text, so they cannot corrupt the ranges either.
fn build_inline_spans(
	raw: &str,
	highlights: &[InlineHighlight],
	line_type: DiffLineType,
	selected: bool,
	scrolled_right: usize,
	pad_width: usize,
	theme: &SharedTheme,
) -> Vec<Span<'static>> {
	let normal = theme.diff_line(line_type, selected);
	let highlighted = theme.diff_line_highlight(line_type, selected);
	let len = raw.len();

	// Step 1: split raw content into (text, is_highlighted) segments using
	// byte ranges that were computed on this same raw string.
	let mut raw_segs: Vec<(String, bool)> = Vec::new();
	let mut cursor = 0usize;
	for hl in highlights {
		let start = hl.start.min(len);
		let end = hl.end.min(len);
		if start > cursor {
			raw_segs.push((raw[cursor..start].to_owned(), false));
		}
		if end > start {
			raw_segs.push((raw[start..end].to_owned(), true));
		}
		cursor = end;
	}
	if cursor < len {
		raw_segs.push((raw[cursor..].to_owned(), false));
	}

	// Step 2: apply tab expansion to each segment independently so that
	// a tab inside one segment does not displace offsets in later segments.
	let expanded: Vec<(String, bool)> = raw_segs
		.into_iter()
		.map(|(t, hl)| (tabs_to_spaces(t), hl))
		.collect();

	// Step 3: reassemble into one string, apply scroll trim and width padding,
	// then re-slice back into styled spans.
	let joined: String =
		expanded.iter().map(|(s, _)| s.as_str()).collect();
	let trimmed = trim_offset(&joined, scrolled_right);
	let trim_byte = joined.len() - trimmed.len();

	let padded = if selected {
		format!("{trimmed:pad_width$}\n")
	} else {
		format!("{trimmed}\n")
	};

	// Step 4: walk the expanded segments, skipping bytes before trim_byte,
	// and produce one Span per visible segment.
	let mut spans: Vec<Span<'static>> = Vec::new();
	let mut byte_pos = 0usize;
	let padded_len = padded.len();
	let mut consumed = 0usize; // bytes of `padded` assigned so far

	for (idx, (text, is_hl)) in expanded.iter().enumerate() {
		let seg_start = byte_pos;
		let seg_end = byte_pos + text.len();
		byte_pos = seg_end;

		let vis_start = seg_start.max(trim_byte);
		if vis_start >= seg_end {
			// Entire segment is scrolled out of view
			continue;
		}

		// Offset into `text` where the visible part begins
		let text_start = vis_start - seg_start;
		let visible_in_seg = &text[text_start..];

		// Map to the corresponding slice of `padded` (which may include padding
		// and trailing newline appended after the last segment).
		let is_last = idx == expanded.len() - 1;
		let span_text = if is_last {
			// Give this segment the rest of `padded` (includes pad + "\n")
			padded[consumed..].to_owned()
		} else {
			let end_in_padded = consumed + visible_in_seg.len();
			let s = padded[consumed..end_in_padded.min(padded_len)]
				.to_owned();
			consumed += visible_in_seg.len();
			s
		};

		if span_text.is_empty() {
			continue;
		}

		let style = if *is_hl { highlighted } else { normal };
		spans.push(Span::styled(span_text, style));
	}

	if spans.is_empty() {
		// Fully scrolled away — emit a bare newline with normal style
		spans.push(Span::styled("\n".to_owned(), normal));
	}

	spans
}

/// Where line `old_line` of the old version of a file is in the working
/// tree version, given the diff from that old version (the index or a
/// commit) to the working tree. A line that the working tree no longer
/// has maps to where it was.
fn old_line_in_workdir(to_workdir: &FileDiff, old_line: u32) -> u32 {
	// lines the working tree has gained on the old version above the line
	let mut shift = 0_i64;

	for line in
		to_workdir.hunks.iter().flat_map(|hunk| hunk.lines.iter())
	{
		match (line.position.old_lineno, line.position.new_lineno) {
			(Some(old), _) if old >= old_line => break,
			(Some(_), None) => shift -= 1,
			(None, Some(_)) => shift += 1,
			_ => {}
		}
	}

	u32::try_from(i64::from(old_line) + shift).unwrap_or(old_line)
}

#[derive(Default)]
struct Current {
	path: String,
	is_stage: bool,
	hash: u64,
}

///
#[derive(Clone, Copy)]
enum Selection {
	Single(usize),
	Multiple(usize, usize),
}

impl Selection {
	const fn get_start(&self) -> usize {
		match self {
			Self::Single(start) | Self::Multiple(start, _) => *start,
		}
	}

	const fn get_end(&self) -> usize {
		match self {
			Self::Single(end) | Self::Multiple(_, end) => *end,
		}
	}

	fn get_top(&self) -> usize {
		match self {
			Self::Single(start) => *start,
			Self::Multiple(start, end) => cmp::min(*start, *end),
		}
	}

	fn get_bottom(&self) -> usize {
		match self {
			Self::Single(start) => *start,
			Self::Multiple(start, end) => cmp::max(*start, *end),
		}
	}

	fn modify(&mut self, direction: Direction, max: usize) {
		let start = self.get_start();
		let old_end = self.get_end();

		*self = match direction {
			Direction::Up => {
				Self::Multiple(start, old_end.saturating_sub(1))
			}

			Direction::Down => {
				Self::Multiple(start, cmp::min(old_end + 1, max))
			}
		};
	}

	fn contains(&self, index: usize) -> bool {
		match self {
			Self::Single(start) => index == *start,
			Self::Multiple(start, end) => {
				if start <= end {
					*start <= index && index <= *end
				} else {
					*end <= index && index <= *start
				}
			}
		}
	}
}

///
pub struct DiffComponent {
	repo: RepoPathRef,
	diff: Option<FileDiff>,
	longest_line: usize,
	pending: bool,
	selection: Selection,
	selected_hunk: Option<usize>,
	current_size: Cell<(u16, u16)>,
	focused: bool,
	current: Current,
	vertical_scroll: VerticalScroll,
	horizontal_scroll: HorizontalScroll,
	queue: Queue,
	theme: SharedTheme,
	key_config: SharedKeyConfig,
	is_immutable: bool,
	/// the commit whose version of the file is the new side of the diff,
	/// when that is not the working tree or the index
	revision: Option<CommitId>,
	options: SharedOptions,
	stage_undo: SharedStageUndo,
	// hunk to select once the diff of this file arrives: (path, is_stage, index line)
	pending_hunk: Option<(String, bool, u32)>,
	// speeds up line-by-line movement while up/down is held
	key_hold: KeyHold<ScrollType>,
}

impl DiffComponent {
	///
	pub fn new(env: &Environment, is_immutable: bool) -> Self {
		Self {
			focused: false,
			queue: env.queue.clone(),
			current: Current::default(),
			pending: false,
			selected_hunk: None,
			diff: None,
			longest_line: 0,
			current_size: Cell::new((0, 0)),
			selection: Selection::Single(0),
			vertical_scroll: VerticalScroll::new(),
			horizontal_scroll: HorizontalScroll::new(),
			theme: env.theme.clone(),
			key_config: env.key_config.clone(),
			is_immutable,
			revision: None,
			repo: env.repo.clone(),
			options: env.options.clone(),
			stage_undo: env.stage_undo.clone(),
			pending_hunk: None,
			key_hold: KeyHold::new(),
		}
	}
	///
	fn can_scroll(&self) -> bool {
		self.diff.as_ref().is_some_and(|diff| diff.lines > 1)
	}
	///
	pub fn current(&self) -> (String, bool) {
		(self.current.path.clone(), self.current.is_stage)
	}
	///
	const fn can_edit_file(&self) -> bool {
		!self.current.path.is_empty()
	}
	/// Says which commit's version of the file the diffs given to
	/// `update` have as their new side, so that the edit key can find the
	/// cursor's line in the working tree file.
	pub const fn set_revision(&mut self, revision: Option<CommitId>) {
		self.revision = revision;
	}
	/// whether the working tree still has the file that the diff is of
	fn file_is_in_workdir(&self) -> bool {
		sync::utils::repo_work_dir(&self.repo.borrow()).is_ok_and(
			|work_dir| {
				Path::new(&work_dir)
					.join(&self.current.path)
					.is_file()
			},
		)
	}
	/// Opens the file that the diff is of in the editor, at `line` if
	/// there is one.
	fn edit_file(&self, line: Option<u32>) {
		// a file of an old commit may be gone by now, and the editor
		// would make a new file of that name
		if self.is_immutable && !self.file_is_in_workdir() {
			self.queue.push(InternalEvent::ShowErrorMsg(format!(
				"{} is not in the working tree",
				self.current.path
			)));
		} else {
			self.queue.push(InternalEvent::OpenExternalEditor(Some(
				(self.current.path.clone(), line),
			)));
		}
	}
	/// Opens the file that the diff is of in the editor, at its first
	/// changed line. This is for the file list beside the diff, which
	/// has no line to open the file at.
	pub fn edit_file_at_first_change(&self) {
		self.edit_file(self.first_changed_file_line());
	}
	/// line of the working tree file that the first change is on
	fn first_changed_file_line(&self) -> Option<u32> {
		let first_change = self
			.diff
			.as_ref()?
			.hunks
			.iter()
			.flat_map(|hunk| hunk.lines.iter())
			.position(|line| {
				matches!(
					line.line_type,
					DiffLineType::Add | DiffLineType::Delete
				)
			})?;

		self.file_line_at(first_change)
	}
	/// line of the working tree file that the cursor is on
	fn cursor_file_line(&self) -> Option<u32> {
		self.file_line_at(self.selection.get_end())
	}
	/// Line of the working tree file that line `cursor` of the diff is
	/// on. A deleted line or a hunk header has no line of its own there,
	/// so the nearest line of the hunk that does stands in, preferring
	/// one below.
	fn file_line_at(&self, cursor: usize) -> Option<u32> {
		let diff = self.diff.as_ref()?;
		let hunk_index = Self::find_selected_hunk(diff, cursor)?;
		let lines_above: usize = diff.hunks[..hunk_index]
			.iter()
			.map(|hunk| hunk.lines.len())
			.sum();
		let (above, from_cursor) = diff.hunks[hunk_index]
			.lines
			.split_at(cursor - lines_above);
		let line = from_cursor
			.iter()
			.chain(above.iter().rev())
			.find_map(|line| line.position.new_lineno)?;

		// a diff that does not end at the working tree numbers lines as
		// the index or the commit has them, and the changes made further
		// up the file since then move them
		let to_workdir = if let Some(revision) = self.revision {
			sync::diff::get_diff_commit_to_workdir(
				&self.repo.borrow(),
				revision,
				&self.current.path,
				None,
			)
		} else if self.current.is_stage {
			sync::diff::get_diff(
				&self.repo.borrow(),
				&self.current.path,
				false,
				None,
			)
		} else {
			return Some(line);
		};

		Some(to_workdir.map_or(line, |to_workdir| {
			old_line_in_workdir(&to_workdir, line)
		}))
	}
	///
	pub fn clear(&mut self, pending: bool) {
		self.current = Current::default();
		self.diff = None;
		self.longest_line = 0;
		self.vertical_scroll.reset();
		self.horizontal_scroll.reset();
		self.selection = Selection::Single(0);
		self.selected_hunk = None;
		self.pending = pending;
	}
	///
	pub fn update(
		&mut self,
		path: String,
		is_stage: bool,
		diff: FileDiff,
	) {
		self.pending = false;

		let hash = hash(&diff);

		if self.current.hash != hash {
			let reset_selection = self.current.path != path;

			self.current = Current {
				path,
				is_stage,
				hash,
			};

			self.diff = Some(diff);

			self.longest_line = self
				.diff
				.iter()
				.flat_map(|diff| diff.hunks.iter())
				.flat_map(|hunk| hunk.lines.iter())
				.map(|line| {
					let converted_content = tabs_to_spaces(
						line.content.as_ref().to_string(),
					);

					converted_content.len()
				})
				.max()
				.map_or(0, |len| {
					// Each hunk uses a 1-character wide vertical bar to its left to indicate
					// selection.
					len + 1
				});

			if reset_selection {
				self.vertical_scroll.reset();
				self.selection = Selection::Single(0);
				self.update_selection(0);
			} else {
				let old_selection = match self.selection {
					Selection::Single(line) => line,
					Selection::Multiple(start, _) => start,
				};
				self.update_selection(old_selection);
			}

			self.apply_pending_hunk();
		}
	}

	/// once the diff of `path` arrives, select the hunk around `index_line`
	/// (a line number in the index version of the file)
	pub fn select_index_line_on_update(
		&mut self,
		path: String,
		is_stage: bool,
		index_line: u32,
	) {
		self.pending_hunk = Some((path, is_stage, index_line));
	}

	fn apply_pending_hunk(&mut self) {
		let Some((path, is_stage, index_line)) = &self.pending_hunk
		else {
			return;
		};
		if *path != self.current.path
			|| *is_stage != self.current.is_stage
		{
			return;
		}
		let (is_stage, index_line) = (*is_stage, *index_line);
		self.pending_hunk = None;

		let Some(diff) = &self.diff else { return };
		// the index is the new side of the staged diff and the old side of the unstaged one
		let hunk_end = |hunk: &asyncgit::sync::diff::Hunk| {
			hunk.lines
				.iter()
				.filter_map(|l| {
					if is_stage {
						l.position.new_lineno
					} else {
						l.position.old_lineno
					}
				})
				.max()
		};
		let hunk_index = diff
			.hunks
			.iter()
			.position(|h| {
				hunk_end(h).is_some_and(|end| end >= index_line)
			})
			.or_else(|| diff.hunks.len().checked_sub(1));

		if let Some(hunk_index) = hunk_index {
			self.select_hunk(hunk_index);
		}
	}

	fn move_selection(&mut self, move_type: ScrollType) {
		self.move_selection_by(move_type, 1);
	}

	/// Like `move_selection`, but `Up` and `Down` move `step` lines.
	fn move_selection_by(
		&mut self,
		move_type: ScrollType,
		step: usize,
	) {
		if let Some(diff) = &self.diff {
			let max = diff.lines.saturating_sub(1);

			let new_start = match move_type {
				ScrollType::Down => {
					self.selection.get_bottom().saturating_add(step)
				}
				ScrollType::Up => {
					self.selection.get_top().saturating_sub(step)
				}
				ScrollType::Home => 0,
				ScrollType::End => max,
				ScrollType::PageDown => {
					self.selection.get_bottom().saturating_add(
						self.current_size.get().1.saturating_sub(1)
							as usize,
					)
				}
				ScrollType::PageUp => {
					self.selection.get_top().saturating_sub(
						self.current_size.get().1.saturating_sub(1)
							as usize,
					)
				}
			};

			self.update_selection(new_start);
		}
	}

	fn update_selection(&mut self, new_start: usize) {
		if let Some(diff) = &self.diff {
			let max = diff.lines.saturating_sub(1);
			let new_start = cmp::min(max, new_start);
			self.selection = Selection::Single(new_start);
			self.selected_hunk =
				Self::find_selected_hunk(diff, new_start);
		}
	}

	fn lines_count(&self) -> usize {
		self.diff.as_ref().map_or(0, |diff| diff.lines)
	}

	fn max_scroll_right(&self) -> usize {
		self.longest_line
			.saturating_sub(self.current_size.get().0.into())
	}

	fn modify_selection(&mut self, direction: Direction) {
		if self.diff.is_some() {
			self.selection.modify(direction, self.lines_count());
		}
	}

	fn copy_selection(&self) {
		if let Some(diff) = &self.diff {
			let lines_to_copy: Vec<&str> =
				diff.hunks
					.iter()
					.flat_map(|hunk| hunk.lines.iter())
					.enumerate()
					.filter_map(|(i, line)| {
						if self.selection.contains(i) {
							Some(line.content.trim_matches(|c| {
								c == '\n' || c == '\r'
							}))
						} else {
							None
						}
					})
					.collect();

			try_or_popup!(
				self,
				"copy to clipboard error:",
				crate::clipboard::copy_string(
					&lines_to_copy.join("\n")
				)
			);
		}
	}

	fn find_selected_hunk(
		diff: &FileDiff,
		line_selected: usize,
	) -> Option<usize> {
		let mut line_cursor = 0_usize;
		for (i, hunk) in diff.hunks.iter().enumerate() {
			let hunk_len = hunk.lines.len();
			let hunk_min = line_cursor;
			let hunk_max = line_cursor + hunk_len;

			let hunk_selected =
				hunk_min <= line_selected && hunk_max > line_selected;

			if hunk_selected {
				return Some(i);
			}

			line_cursor += hunk_len;
		}

		None
	}

	fn get_text(&self, width: u16, height: u16) -> Vec<Line<'_>> {
		if let Some(diff) = &self.diff {
			return if diff.hunks.is_empty() {
				self.get_text_binary(diff)
			} else {
				let mut res: Vec<Line> = Vec::new();

				let min = self.vertical_scroll.get_top();
				let max = min + height as usize;

				let mut line_cursor = 0_usize;
				let mut lines_added = 0_usize;

				for (i, hunk) in diff.hunks.iter().enumerate() {
					let hunk_selected = self.focused()
						&& self.selected_hunk.is_some_and(|s| s == i);

					if lines_added >= height as usize {
						break;
					}

					let hunk_len = hunk.lines.len();
					let hunk_min = line_cursor;
					let hunk_max = line_cursor + hunk_len;

					if Self::hunk_visible(
						hunk_min, hunk_max, min, max,
					) {
						for (i, line) in hunk.lines.iter().enumerate()
						{
							if line_cursor >= min
								&& line_cursor <= max
							{
								res.push(Self::get_line_to_add(
									width,
									line,
									self.focused()
										&& self
											.selection
											.contains(line_cursor),
									hunk_selected,
									i == hunk_len - 1,
									&self.theme,
									self.horizontal_scroll
										.get_right(),
								));
								lines_added += 1;
							}

							line_cursor += 1;
						}
					} else {
						line_cursor += hunk_len;
					}
				}

				res
			};
		}

		vec![]
	}

	fn get_text_binary(&self, diff: &FileDiff) -> Vec<Line<'_>> {
		let is_positive = diff.size_delta >= 0;
		let delta_byte_size =
			ByteSize::b(diff.size_delta.unsigned_abs());
		let sign = if is_positive { "+" } else { "-" };
		vec![Line::from(vec![
			Span::raw(Cow::from("size: ")),
			Span::styled(
				Cow::from(format!("{}", ByteSize::b(diff.sizes.0))),
				self.theme.text(false, false),
			),
			Span::raw(Cow::from(" -> ")),
			Span::styled(
				Cow::from(format!("{}", ByteSize::b(diff.sizes.1))),
				self.theme.text(false, false),
			),
			Span::raw(Cow::from(" (")),
			Span::styled(
				Cow::from(format!("{sign}{delta_byte_size:}")),
				self.theme.diff_line(
					if is_positive {
						DiffLineType::Add
					} else {
						DiffLineType::Delete
					},
					false,
				),
			),
			Span::raw(Cow::from(")")),
		])]
	}

	fn get_line_to_add<'a>(
		width: u16,
		line: &'a DiffLine,
		selected: bool,
		selected_hunk: bool,
		end_of_hunk: bool,
		theme: &SharedTheme,
		scrolled_right: usize,
	) -> Line<'a> {
		let style = theme.diff_hunk_marker(selected_hunk);

		let is_content_line =
			matches!(line.line_type, DiffLineType::None);

		let left_side_of_line = if end_of_hunk {
			Span::styled(Cow::from(symbols::line::BOTTOM_LEFT), style)
		} else {
			match line.line_type {
				DiffLineType::Header => Span::styled(
					Cow::from(symbols::line::TOP_LEFT),
					style,
				),
				_ => Span::styled(
					Cow::from(symbols::line::VERTICAL),
					style,
				),
			}
		};

		let content =
			if !is_content_line && line.content.as_ref().is_empty() {
				theme.line_break()
			} else {
				tabs_to_spaces(line.content.as_ref().to_string())
			};
		let content = trim_offset(&content, scrolled_right);

		let filled = if selected {
			format!("{content:w$}\n", w = width as usize)
		} else {
			format!("{content}\n")
		};

		// When the line carries word-level highlight ranges, emit one span
		// per segment so changed words are visually distinguished.
		// Pass the raw content (before tab expansion / scroll trim) so that
		// the pre-computed byte offsets remain valid.
		if !line.inline_highlights.is_empty() {
			let raw = if !is_content_line
				&& line.content.as_ref().is_empty()
			{
				theme.line_break()
			} else {
				line.content.as_ref().to_string()
			};
			let spans = build_inline_spans(
				&raw,
				&line.inline_highlights,
				line.line_type,
				selected,
				scrolled_right,
				width as usize,
				theme,
			);
			let mut result = vec![left_side_of_line];
			result.extend(spans);
			return Line::from(result);
		}

		Line::from(vec![
			left_side_of_line,
			Span::styled(
				Cow::from(filled),
				theme.diff_line(line.line_type, selected),
			),
		])
	}

	const fn hunk_visible(
		hunk_min: usize,
		hunk_max: usize,
		min: usize,
		max: usize,
	) -> bool {
		// full overlap
		if hunk_min <= min && hunk_max >= max {
			return true;
		}

		// partly overlap
		if (hunk_min >= min && hunk_min <= max)
			|| (hunk_max >= min && hunk_max <= max)
		{
			return true;
		}

		false
	}

	fn unstage_hunk(&self) -> Result<()> {
		if let Some(diff) = &self.diff {
			if let Some(hunk) = self.selected_hunk {
				let hash = diff.hunks[hunk].header_hash;
				sync::unstage_hunk(
					&self.repo.borrow(),
					&self.current.path,
					hash,
					Some(self.options.borrow().diff_options()),
				)?;
				self.queue_update();
			}
		}

		Ok(())
	}

	fn stage_hunk(&self) -> Result<()> {
		if let Some(diff) = &self.diff {
			if let Some(hunk) = self.selected_hunk {
				if diff.untracked {
					sync::stage_add_file(
						&self.repo.borrow(),
						Path::new(&self.current.path),
					)?;
				} else {
					let hash = diff.hunks[hunk].header_hash;
					sync::stage_hunk(
						&self.repo.borrow(),
						&self.current.path,
						hash,
						Some(self.options.borrow().diff_options()),
					)?;
				}

				self.queue_update();
			}
		}

		Ok(())
	}

	fn queue_update(&self) {
		self.queue.push(InternalEvent::Update(NeedsUpdate::ALL));
	}

	fn reset_hunk(&self) {
		if let Some(diff) = &self.diff {
			if let Some(hunk) = self.selected_hunk {
				let hash = diff.hunks[hunk].header_hash;

				self.queue.push(InternalEvent::ConfirmAction(
					Action::ResetHunk(
						self.current.path.clone(),
						hash,
					),
				));
			}
		}
	}

	fn reset_lines(&self) {
		self.queue.push(InternalEvent::ConfirmAction(
			Action::ResetLines(
				self.current.path.clone(),
				self.selected_lines(),
			),
		));
	}

	fn stage_lines(&self) {
		if let Some(diff) = &self.diff {
			//TODO: support untracked files as well
			if !diff.untracked {
				let selected_lines = self.selected_lines();

				try_or_popup!(
					self,
					"(un)stage lines:",
					self.run_staging(|| sync::stage_lines(
						&self.repo.borrow(),
						&self.current.path,
						self.is_stage(),
						&selected_lines,
					))
				);

				self.queue_update();
			}
		}
	}

	fn selected_lines(&self) -> Vec<DiffLinePosition> {
		self.diff
			.as_ref()
			.map(|diff| {
				diff.hunks
					.iter()
					.flat_map(|hunk| hunk.lines.iter())
					.enumerate()
					.filter_map(|(i, line)| {
						let is_add_or_delete = line.line_type
							== DiffLineType::Add
							|| line.line_type == DiffLineType::Delete;
						if self.selection.contains(i)
							&& is_add_or_delete
						{
							Some(line.position)
						} else {
							None
						}
					})
					.collect()
			})
			.unwrap_or_default()
	}

	fn reset_untracked(&self) {
		self.queue.push(InternalEvent::ConfirmAction(Action::Reset(
			ResetItem {
				path: self.current.path.clone(),
			},
		)));
	}

	fn stage_unstage_hunk(&self) -> Result<()> {
		if self.current.is_stage {
			self.unstage_hunk()?;
		} else {
			self.stage_hunk()?;
		}

		Ok(())
	}

	/// run a staging operation so that it can be undone, and, like the
	/// file lists do, report when it emptied the side this diff shows
	fn run_staging<T, E>(
		&self,
		op: impl FnOnce() -> Result<T, E>,
	) -> Result<T, E> {
		let res = self.stage_undo.borrow_mut().record(
			&self.repo.borrow(),
			!self.is_stage(),
			op,
		)?;

		if self.side_is_empty() {
			self.queue.push(InternalEvent::StatusLastFileMoved);
		}

		Ok(res)
	}

	fn side_is_empty(&self) -> bool {
		let repo = self.repo.borrow();
		if self.is_stage() {
			sync::status::get_status(
				&repo,
				sync::status::StatusType::Stage,
				None,
			)
			.is_ok_and(|items| items.is_empty())
		} else {
			sync::is_workdir_clean(
				&repo,
				self.options.borrow().status_show_untracked(),
			)
			.unwrap_or(false)
		}
	}

	fn stage_unstage_file(&self) -> Result<()> {
		let repo = self.repo.borrow();
		if self.current.is_stage {
			sync::reset_stage(&repo, &self.current.path)?;
		} else {
			let path = Path::new(&self.current.path);
			// a deleted file has to be staged as a removal
			if Path::new(&sync::utils::repo_work_dir(&repo)?)
				.join(path)
				.exists()
			{
				sync::stage_add_file(&repo, path)?;
			} else {
				sync::stage_addremoved(&repo, path)?;
			}
		}

		self.queue_update();

		Ok(())
	}

	fn calc_hunk_move_target(
		&self,
		direction: isize,
	) -> Option<usize> {
		let diff = self.diff.as_ref()?;
		if diff.hunks.is_empty() {
			return None;
		}
		let max = diff.hunks.len() - 1;
		let target_index = self.selected_hunk.map_or(0, |i| {
			let target = if direction >= 0 {
				i.saturating_add(direction.unsigned_abs())
			} else {
				i.saturating_sub(direction.unsigned_abs())
			};
			std::cmp::min(max, target)
		});
		Some(target_index)
	}

	fn diff_hunk_move_up_down(&mut self, direction: isize) {
		if self.diff.is_none() {
			return;
		}
		let hunk_index = self.calc_hunk_move_target(direction);
		// return if selected_hunk not change
		if self.selected_hunk == hunk_index {
			return;
		}
		if let Some(hunk_index) = hunk_index {
			self.select_hunk(hunk_index);
		}
	}

	fn select_hunk(&mut self, hunk_index: usize) {
		let Some(diff) = &self.diff else { return };
		let line_index = diff
			.hunks
			.iter()
			.take(hunk_index)
			.fold(0, |sum, hunk| sum + hunk.lines.len());
		let hunk = &diff.hunks[hunk_index];
		self.selection = Selection::Single(line_index);
		self.selected_hunk = Some(hunk_index);
		self.vertical_scroll.move_area_to_visible(
			self.current_size.get().1 as usize,
			line_index,
			line_index.saturating_add(hunk.lines.len()),
		);
	}

	const fn is_stage(&self) -> bool {
		self.current.is_stage
	}
}

impl DrawableComponent for DiffComponent {
	fn draw(&self, f: &mut Frame, r: Rect) -> Result<()> {
		self.current_size.set((
			r.width.saturating_sub(2),
			r.height.saturating_sub(2),
		));

		let current_width = self.current_size.get().0;
		let current_height = self.current_size.get().1;

		self.vertical_scroll.update(
			self.selection.get_end(),
			self.lines_count(),
			usize::from(current_height),
		);

		self.horizontal_scroll.update_no_selection(
			self.longest_line,
			current_width.into(),
		);

		let title = format!(
			"{}{}",
			strings::title_diff(&self.key_config),
			self.current.path
		);

		let txt = if self.pending {
			vec![Line::from(vec![Span::styled(
				Cow::from(strings::loading_text(&self.key_config)),
				self.theme.text(false, false),
			)])]
		} else {
			self.get_text(r.width, current_height)
		};

		f.render_widget(
			Paragraph::new(txt).block(
				Block::default()
					.title(Span::styled(
						title.as_str(),
						self.theme.title(self.focused()),
					))
					.borders(Borders::ALL)
					.border_style(self.theme.block(self.focused())),
			),
			r,
		);

		if self.focused() {
			self.vertical_scroll.draw(f, r, &self.theme);

			if self.max_scroll_right() > 0 {
				self.horizontal_scroll.draw(f, r, &self.theme);
			}
		}

		Ok(())
	}
}

impl Component for DiffComponent {
	fn commands(
		&self,
		out: &mut Vec<CommandInfo>,
		_force_all: bool,
	) -> CommandBlocking {
		out.push(CommandInfo::new(
			strings::commands::scroll(&self.key_config),
			self.can_scroll(),
			self.focused(),
		));
		out.push(CommandInfo::new(
			strings::commands::diff_hunk_next(&self.key_config),
			self.calc_hunk_move_target(1) != self.selected_hunk,
			self.focused(),
		));
		out.push(CommandInfo::new(
			strings::commands::diff_hunk_prev(&self.key_config),
			self.calc_hunk_move_target(-1) != self.selected_hunk,
			self.focused(),
		));
		out.push(
			CommandInfo::new(
				strings::commands::diff_home_end(&self.key_config),
				self.can_scroll(),
				self.focused(),
			)
			.hidden(),
		);

		out.push(CommandInfo::new(
			strings::commands::edit_item(&self.key_config),
			self.can_edit_file(),
			self.focused() && self.can_edit_file(),
		));

		if !self.is_immutable {
			out.push(CommandInfo::new(
				strings::commands::diff_hunk_remove(&self.key_config),
				self.selected_hunk.is_some(),
				self.focused() && self.is_stage(),
			));
			out.push(CommandInfo::new(
				strings::commands::diff_hunk_add(&self.key_config),
				self.selected_hunk.is_some(),
				self.focused() && !self.is_stage(),
			));
			out.push(CommandInfo::new(
				strings::commands::diff_hunk_revert(&self.key_config),
				self.selected_hunk.is_some(),
				self.focused() && !self.is_stage(),
			));
			out.push(CommandInfo::new(
				strings::commands::diff_lines_revert(
					&self.key_config,
				),
				//TODO: only if any modifications are selected
				true,
				self.focused() && !self.is_stage(),
			));
			out.push(CommandInfo::new(
				strings::commands::diff_lines_stage(&self.key_config),
				//TODO: only if any modifications are selected
				true,
				self.focused() && !self.is_stage(),
			));
			out.push(CommandInfo::new(
				strings::commands::diff_lines_unstage(
					&self.key_config,
				),
				//TODO: only if any modifications are selected
				true,
				self.focused() && self.is_stage(),
			));
			out.push(CommandInfo::new(
				strings::commands::diff_file_stage(&self.key_config),
				self.diff.is_some(),
				self.focused() && !self.is_stage(),
			));
			out.push(CommandInfo::new(
				strings::commands::diff_file_unstage(
					&self.key_config,
				),
				self.diff.is_some(),
				self.focused() && self.is_stage(),
			));
		}

		out.push(CommandInfo::new(
			strings::commands::copy(&self.key_config),
			true,
			self.focused(),
		));

		CommandBlocking::PassingOn
	}

	#[allow(clippy::cognitive_complexity, clippy::too_many_lines)]
	fn event(&mut self, ev: &Event) -> Result<EventState> {
		if self.focused() {
			if let Event::Key(e) = ev {
				let is_move_key =
					key_match(e, self.key_config.keys.move_down)
						|| key_match(e, self.key_config.keys.move_up);
				if !is_move_key {
					self.key_hold.reset();
				}
				return if key_match(e, self.key_config.keys.move_down)
				{
					let step = self.key_hold.press(ScrollType::Down);
					self.move_selection_by(ScrollType::Down, step);
					Ok(EventState::Consumed)
				} else if key_match(
					e,
					self.key_config.keys.shift_down,
				) {
					self.modify_selection(Direction::Down);
					Ok(EventState::Consumed)
				} else if key_match(e, self.key_config.keys.shift_up)
				{
					self.modify_selection(Direction::Up);
					Ok(EventState::Consumed)
				} else if key_match(e, self.key_config.keys.end) {
					self.move_selection(ScrollType::End);
					Ok(EventState::Consumed)
				} else if key_match(e, self.key_config.keys.home) {
					self.move_selection(ScrollType::Home);
					Ok(EventState::Consumed)
				} else if key_match(e, self.key_config.keys.move_up) {
					let step = self.key_hold.press(ScrollType::Up);
					self.move_selection_by(ScrollType::Up, step);
					Ok(EventState::Consumed)
				} else if key_match(e, self.key_config.keys.page_up) {
					self.move_selection(ScrollType::PageUp);
					Ok(EventState::Consumed)
				} else if key_match(e, self.key_config.keys.page_down)
				{
					self.move_selection(ScrollType::PageDown);
					Ok(EventState::Consumed)
				} else if key_match(
					e,
					self.key_config.keys.move_right,
				) {
					self.horizontal_scroll
						.move_right(HorizontalScrollType::Right);
					Ok(EventState::Consumed)
				} else if key_match(e, self.key_config.keys.move_left)
				{
					// at the left edge a press of left is passed on,
					// for whoever shows the diff to go back from it
					let scrolled = self
						.horizontal_scroll
						.move_right(HorizontalScrollType::Left);
					Ok((scrolled
						|| !key_goes_back(e, &self.key_config.keys))
					.into())
				} else if key_match(
					e,
					self.key_config.keys.diff_hunk_next,
				) {
					self.diff_hunk_move_up_down(1);
					Ok(EventState::Consumed)
				} else if key_match(
					e,
					self.key_config.keys.diff_hunk_prev,
				) {
					self.diff_hunk_move_up_down(-1);
					Ok(EventState::Consumed)
				} else if key_match(e, self.key_config.keys.edit_file)
					&& self.can_edit_file()
				{
					self.edit_file(self.cursor_file_line());
					Ok(EventState::Consumed)
				} else if key_match(
					e,
					self.key_config.keys.stage_unstage_item,
				) && !self.is_immutable
				{
					try_or_popup!(
						self,
						"hunk error:",
						self.run_staging(|| self.stage_unstage_hunk())
					);

					Ok(EventState::Consumed)
				} else if key_match(
					e,
					self.key_config.keys.diff_stage_file,
				) && !self.is_immutable
					&& self.diff.is_some()
				{
					try_or_popup!(
						self,
						"(un)stage file:",
						self.run_staging(|| self.stage_unstage_file())
					);

					Ok(EventState::Consumed)
				} else if key_match(
					e,
					self.key_config.keys.status_reset_item,
				) && !self.is_immutable
					&& !self.is_stage()
				{
					if let Some(diff) = &self.diff {
						if diff.untracked {
							self.reset_untracked();
						} else {
							self.reset_hunk();
						}
					}
					Ok(EventState::Consumed)
				} else if key_match(
					e,
					self.key_config.keys.diff_stage_lines,
				) && !self.is_immutable
				{
					self.stage_lines();
					Ok(EventState::Consumed)
				} else if key_match(
					e,
					self.key_config.keys.diff_reset_lines,
				) && !self.is_immutable
					&& !self.is_stage()
				{
					if let Some(diff) = &self.diff {
						//TODO: reset untracked lines
						if !diff.untracked {
							self.reset_lines();
						}
					}
					Ok(EventState::Consumed)
				} else if key_match(e, self.key_config.keys.copy) {
					self.copy_selection();
					Ok(EventState::Consumed)
				} else {
					Ok(EventState::NotConsumed)
				};
			}
		}

		Ok(EventState::NotConsumed)
	}

	fn focused(&self) -> bool {
		self.focused
	}
	fn focus(&mut self, focus: bool) {
		self.focused = focus;
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		app::Environment, queue::InternalEvent, ui::style::Theme,
	};
	use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
	use std::io::Write;
	use std::rc::Rc;
	use tempfile::NamedTempFile;

	fn hunk(
		old_lines: std::ops::Range<u32>,
	) -> asyncgit::sync::diff::Hunk {
		asyncgit::sync::diff::Hunk {
			header_hash: u64::from(old_lines.start),
			lines: old_lines
				.map(|n| DiffLine {
					content: "".into(),
					line_type: DiffLineType::Delete,
					position: DiffLinePosition {
						old_lineno: Some(n),
						new_lineno: None,
					},
					inline_highlights: Vec::new(),
				})
				.collect(),
		}
	}

	#[test]
	fn test_pending_hunk_selected_when_its_diff_arrives() {
		let env = Environment::test_env();
		let mut diff = DiffComponent::new(&env, false);
		let file_diff = asyncgit::FileDiff {
			hunks: vec![hunk(1..4), hunk(20..24)],
			lines: 7,
			..Default::default()
		};

		diff.select_index_line_on_update("f".into(), false, 21);

		// a diff of another file leaves the request pending
		let other_diff = asyncgit::FileDiff {
			hunks: vec![hunk(5..6)],
			lines: 1,
			..Default::default()
		};
		diff.update("g".into(), false, other_diff);
		assert!(diff.pending_hunk.is_some());

		diff.update("f".into(), false, file_diff);
		assert_eq!(diff.selected_hunk, Some(1));
		assert!(diff.pending_hunk.is_none());
	}

	#[test]
	fn test_line_break() {
		let diff_line = DiffLine {
			content: "".into(),
			line_type: DiffLineType::Add,
			position: Default::default(),
			inline_highlights: Vec::new(),
		};

		{
			let default_theme = Rc::new(Theme::default());

			assert_eq!(
				DiffComponent::get_line_to_add(
					4,
					&diff_line,
					false,
					false,
					false,
					&default_theme,
					0
				)
				.spans
				.last()
				.unwrap(),
				&Span::styled(
					Cow::from("¶\n"),
					default_theme
						.diff_line(diff_line.line_type, false)
				)
			);
		}

		{
			let mut file = NamedTempFile::new().unwrap();

			writeln!(
				file,
				r#"
(
	line_break: Some("+")
)
"#
			)
			.unwrap();

			let theme =
				Rc::new(Theme::init(&file.path().to_path_buf()));

			assert_eq!(
				DiffComponent::get_line_to_add(
					4, &diff_line, false, false, false, &theme, 0
				)
				.spans
				.last()
				.unwrap(),
				&Span::styled(
					Cow::from("+\n"),
					theme.diff_line(diff_line.line_type, false)
				)
			);
		}
	}

	#[test]
	fn diff_component_opens_editor_for_current_file() {
		let env = Environment::test_env();
		let mut diff = DiffComponent::new(&env, false);

		diff.focus(true);
		diff.current.path = String::from("src/main.rs");

		let event = Event::Key(KeyEvent::new(
			KeyCode::Char('e'),
			KeyModifiers::empty(),
		));

		assert!(matches!(
			diff.event(&event).unwrap(),
			EventState::Consumed
		));

		let event = env.queue.pop();
		assert!(matches!(
			event,
			Some(InternalEvent::OpenExternalEditor(Some((path, None))))
				if path == "src/main.rs"
		));
	}

	#[test]
	fn diff_component_of_a_commit_offers_edit_but_not_staging() {
		let env = Environment::test_env();
		let mut diff = DiffComponent::new(&env, true);
		diff.focus(true);
		diff.current.path = String::from("src/main.rs");

		let mut commands = Vec::new();
		diff.commands(&mut commands, false);

		let edit = strings::commands::edit_item(&env.key_config);
		assert!(commands
			.iter()
			.any(|command| command.text.name == edit.name
				&& command.enabled));
		let stage = strings::commands::diff_hunk_add(&env.key_config);
		assert!(!commands
			.iter()
			.any(|command| command.text.name == stage.name));
	}

	fn line(old: Option<u32>, new: Option<u32>) -> DiffLine {
		DiffLine {
			content: "".into(),
			line_type: DiffLineType::None,
			position: DiffLinePosition {
				old_lineno: old,
				new_lineno: new,
			},
			inline_highlights: Vec::new(),
		}
	}

	fn file_diff(lines: Vec<DiffLine>) -> FileDiff {
		FileDiff {
			lines: lines.len(),
			hunks: vec![asyncgit::sync::diff::Hunk {
				header_hash: 0,
				lines,
			}],
			..Default::default()
		}
	}

	#[test]
	fn diff_component_opens_editor_at_the_line_under_the_cursor() {
		let env = Environment::test_env();
		let mut diff = DiffComponent::new(&env, false);
		diff.focus(true);
		diff.update(
			"src/main.rs".into(),
			false,
			file_diff(vec![
				line(None, None), // hunk header
				line(Some(17), Some(17)),
				line(Some(18), None),
				line(None, Some(18)),
				line(Some(19), Some(19)),
			]),
		);

		let mut opened_line = |cursor: usize| {
			diff.update_selection(cursor);
			diff.event(&Event::Key(KeyEvent::new(
				KeyCode::Char('e'),
				KeyModifiers::empty(),
			)))
			.unwrap();
			match env.queue.pop() {
				Some(InternalEvent::OpenExternalEditor(Some((
					_,
					line,
				)))) => line,
				_ => panic!("editor was not opened"),
			}
		};

		assert_eq!(opened_line(1), Some(17));
		assert_eq!(opened_line(3), Some(18));
		// the header and the deleted line take the line below them
		assert_eq!(opened_line(0), Some(17));
		assert_eq!(opened_line(2), Some(18));
	}

	#[test]
	fn diff_component_opens_editor_at_the_first_changed_line() {
		let changed = |line_type, old, new| DiffLine {
			line_type,
			..line(old, new)
		};
		let opened_line = |lines: Vec<DiffLine>| {
			let env = Environment::test_env();
			let mut diff = DiffComponent::new(&env, false);
			diff.update(
				"src/main.rs".into(),
				false,
				file_diff(lines),
			);
			diff.edit_file_at_first_change();
			match env.queue.pop() {
				Some(InternalEvent::OpenExternalEditor(Some((
					_,
					line,
				)))) => line,
				_ => panic!("editor was not opened"),
			}
		};

		assert_eq!(
			opened_line(vec![
				line(None, None), // hunk header
				line(Some(17), Some(17)),
				changed(DiffLineType::Add, None, Some(18)),
				changed(DiffLineType::Add, None, Some(19)),
				line(Some(18), Some(20)),
			]),
			Some(18)
		);
		// a deleted line takes the line below it
		assert_eq!(
			opened_line(vec![
				line(None, None), // hunk header
				line(Some(17), Some(17)),
				changed(DiffLineType::Delete, Some(18), None),
				line(Some(19), Some(18)),
			]),
			Some(18)
		);
		// nothing to go by, as with a binary file
		assert_eq!(opened_line(Vec::new()), None);
	}

	#[test]
	fn index_lines_move_with_the_unstaged_changes_above_them() {
		let unstaged = file_diff(vec![
			line(None, None), // hunk header
			line(Some(4), Some(4)),
			line(Some(5), None),
			line(None, Some(5)),
			line(None, Some(6)),
			line(Some(6), Some(7)),
		]);

		assert_eq!(old_line_in_workdir(&unstaged, 4), 4);
		// replaced in the working tree, so it is where it was
		assert_eq!(old_line_in_workdir(&unstaged, 5), 5);
		assert_eq!(old_line_in_workdir(&unstaged, 6), 7);
		assert_eq!(old_line_in_workdir(&unstaged, 20), 21);
	}
}
