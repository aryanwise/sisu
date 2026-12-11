use std::{borrow::Cow, ops::Range};

use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable, GlobalElementId,
    InspectorElementId, KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels,
    Point, Role, SharedString, Style, TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window,
    WrappedLine, actions, div, fill, point, prelude::*, px, relative, rgb, rgba, size,
};
use unicode_segmentation::UnicodeSegmentation;

actions!(
    sisu_input,
    [
        Backspace,
        ForwardDelete,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        LineStart,
        LineEnd,
        SelectAll,
        Newline,
        Copy,
        Cut,
        Paste,
    ]
);

const ACCENT: u32 = 0xcc7d5e;
const MASK: char = '•';

/// The composer and settings fields share the system text input handler. All internal
/// offsets are UTF-8 bytes. Native input services use UTF-16 code units.
pub struct TextInput {
    focus: FocusHandle,
    content: String,
    placeholder: SharedString,
    multiline: bool,
    masked: bool,
    caret: usize,
    anchor: usize,
    marked: Option<Range<usize>>,
    layout: Option<InputLayout>,
    scroll: Point<Pixels>,
    dragging: bool,
    preferred_column: Option<Pixels>,
}

impl TextInput {
    pub fn new(
        cx: &mut App,
        placeholder: impl Into<SharedString>,
        multiline: bool,
        masked: bool,
    ) -> Self {
        Self {
            focus: cx.focus_handle(),
            content: String::new(),
            placeholder: placeholder.into(),
            multiline,
            masked,
            caret: 0,
            anchor: 0,
            marked: None,
            layout: None,
            scroll: point(px(0.), px(0.)),
            dragging: false,
            preferred_column: None,
        }
    }

    pub fn bind_keys(cx: &mut App) {
        let context = Some("SisuTextInput");
        let [select_all, copy, cut, paste] = if cfg!(target_os = "macos") {
            ["cmd-a", "cmd-c", "cmd-x", "cmd-v"]
        } else {
            ["ctrl-a", "ctrl-c", "ctrl-x", "ctrl-v"]
        };
        cx.bind_keys([
            KeyBinding::new("backspace", Backspace, context),
            KeyBinding::new("delete", ForwardDelete, context),
            KeyBinding::new("left", Left, context),
            KeyBinding::new("right", Right, context),
            KeyBinding::new("up", Up, context),
            KeyBinding::new("down", Down, context),
            KeyBinding::new("shift-left", SelectLeft, context),
            KeyBinding::new("shift-right", SelectRight, context),
            KeyBinding::new("shift-up", SelectUp, context),
            KeyBinding::new("shift-down", SelectDown, context),
            KeyBinding::new("home", LineStart, context),
            KeyBinding::new("end", LineEnd, context),
            KeyBinding::new("enter", Newline, context),
            KeyBinding::new("shift-enter", Newline, context),
            KeyBinding::new(select_all, SelectAll, context),
            KeyBinding::new(copy, Copy, context),
            KeyBinding::new(cut, Cut, context),
            KeyBinding::new(paste, Paste, context),
        ]);
    }

    pub fn value(&self) -> &str {
        &self.content
    }

    pub fn set_value(&mut self, value: impl Into<String>, cx: &mut Context<Self>) {
        self.content = self.normalized(&value.into()).into_owned();
        self.anchor = self.content.len();
        self.caret = self.anchor;
        self.marked = None;
        self.layout = None;
        self.scroll = point(px(0.), px(0.));
        self.preferred_column = None;
        cx.notify();
    }

    fn normalized<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let text = if text.contains('\r') {
            Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            Cow::Borrowed(text)
        };
        if !self.multiline && text.contains('\n') {
            return Cow::Owned(text.replace('\n', " "));
        }
        text
    }

    fn selection(&self) -> Range<usize> {
        self.anchor.min(self.caret)..self.anchor.max(self.caret)
    }

    fn utf16_range(&self, range: Range<usize>) -> Range<usize> {
        utf16_offset(&self.content, range.start)..utf16_offset(&self.content, range.end)
    }

    fn byte_range(&self, range: Range<usize>) -> Range<usize> {
        let start = byte_offset(&self.content, range.start);
        start..byte_offset(&self.content, range.end).max(start)
    }

    fn replacement_range(&self, range: Option<Range<usize>>) -> Range<usize> {
        range
            .map(|range| self.byte_range(range))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection())
    }

    fn display_offset(&self, offset: usize) -> usize {
        if self.masked {
            utf16_offset(&self.content, offset) * MASK.len_utf8()
        } else {
            offset
        }
    }

    fn source_offset(&self, display_offset: usize) -> usize {
        if self.masked {
            byte_offset(&self.content, display_offset / MASK.len_utf8())
        } else {
            display_offset
        }
    }

    fn position_caret(
        &mut self,
        offset: usize,
        extend: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.caret = offset;
        if !extend {
            self.anchor = offset;
        }
        self.preferred_column = None;
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn adjacent_boundary(&self, forward: bool) -> usize {
        let boundaries = self.content.grapheme_indices(true);
        if forward {
            boundaries
                .map(|(index, _)| index)
                .find(|&index| index > self.caret)
                .unwrap_or(self.content.len())
        } else {
            boundaries
                .rev()
                .map(|(index, _)| index)
                .find(|&index| index < self.caret)
                .unwrap_or(0)
        }
    }

    fn move_horizontal(
        &mut self,
        forward: bool,
        extend: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let selected = self.selection();
        let offset = if extend || selected.is_empty() {
            self.adjacent_boundary(forward)
        } else if forward {
            selected.end
        } else {
            selected.start
        };
        self.position_caret(offset, extend, window, cx);
    }

    fn move_vertical(&mut self, down: bool, extend: bool, window: &Window, cx: &mut Context<Self>) {
        if !self.multiline {
            return;
        }
        let Some(layout) = self.layout.as_ref() else {
            return;
        };
        let position = layout.point_at(self.display_offset(self.caret));
        let column = self.preferred_column.unwrap_or(position.x);
        let direction = if down { 1. } else { -1. };
        let index = layout.index_at(point(column, position.y + layout.line_height * direction));
        self.position_caret(self.source_offset(index), extend, window, cx);
        self.preferred_column = Some(column);
    }

    fn move_to_line_edge(&mut self, end: bool, window: &Window, cx: &mut Context<Self>) {
        let offset = if end {
            self.content[self.caret..]
                .find('\n')
                .map_or(self.content.len(), |index| self.caret + index)
        } else {
            self.content[..self.caret]
                .rfind('\n')
                .map_or(0, |index| index + 1)
        };
        self.position_caret(offset, false, window, cx);
    }

    fn delete_in_direction(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.selection().is_empty() && self.marked.is_none() {
            self.anchor = self.adjacent_boundary(forward);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.anchor = 0;
        self.position_caret(self.content.len(), true, window, cx);
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let selected = self.selection();
        if !self.masked && !selected.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.content[selected].to_owned()));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selection().is_empty() {
            self.copy(&Copy, window, cx);
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn paste_action(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text, window, cx);
        }
    }

    fn click(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.dragging = true;
        if let Some(layout) = &self.layout {
            let index = layout.index_at(event.position - layout.origin());
            self.position_caret(self.source_offset(index), event.modifiers.shift, window, cx);
        }
    }

    fn drag(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.dragging
            && let Some(layout) = &self.layout
        {
            let index = layout.index_at(event.position - layout.origin());
            self.position_caret(self.source_offset(index), true, window, cx);
        }
    }

    fn release(&mut self, _: &gpui::MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.dragging = false;
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let bytes = self.byte_range(range);
        let adjusted = self.utf16_range(bytes.clone());
        let text = if self.masked {
            mask_text(adjusted.len())
        } else {
            self.content[bytes].to_owned()
        };
        *actual = Some(adjusted);
        Some(text)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.utf16_range(self.selection()),
            reversed: self.caret < self.anchor,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.byte_range(range);
        self.anchor = range.start;
        self.position_caret(range.end, true, window, cx);
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.clone().map(|range| self.utf16_range(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.replacement_range(range);
        let text = self.normalized(text);
        self.anchor = range.start + text.len();
        self.caret = self.anchor;
        self.marked = None;
        self.content.replace_range(range, &text);
        self.layout = None;
        self.preferred_column = None;
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.replacement_range(range);
        let text = self.normalized(text);
        let start = range.start;
        let end = start + text.len();
        let (anchor, caret) = selected_utf16.map_or((end, end), |selected| {
            (
                start + byte_offset(&text, selected.start),
                start + byte_offset(&text, selected.end),
            )
        });
        self.marked = (start < end).then_some(start..end);
        self.anchor = anchor;
        self.caret = caret;
        self.content.replace_range(range, &text);
        self.layout = None;
        self.preferred_column = None;
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.layout.as_ref()?;
        let range = self.byte_range(range);
        let start = self.display_offset(range.start);
        let end = self.display_offset(range.end);
        if let Some(bounds) = layout.selection_bounds(start..end).into_iter().next() {
            return Some(bounds);
        }
        Some(Bounds::new(
            layout.origin() + layout.point_at(start),
            size(px(1.), layout.line_height),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        let Some(layout) = &self.layout else {
            return Vec::new();
        };
        let bytes = self.byte_range(range);
        layout.selection_bounds(self.display_offset(bytes.start)..self.display_offset(bytes.end))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let layout = self.layout.as_ref()?;
        layout.bounds.localize(&position)?;
        let index = layout.index_at(position - layout.origin());
        Some(utf16_offset(&self.content, self.source_offset(index)))
    }
}

fn utf16_offset(text: &str, byte: usize) -> usize {
    text[..byte].encode_utf16().count()
}

fn byte_offset(text: &str, utf16: usize) -> usize {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        if units >= utf16 {
            return index;
        }
        units += ch.len_utf16();
    }
    text.len()
}

fn mask_text(units: usize) -> String {
    std::iter::repeat_n(MASK, units).collect()
}

struct LaidOutLine {
    text: WrappedLine,
    start: usize,
    y: Pixels,
}

struct InputLayout {
    lines: Vec<LaidOutLine>,
    line_height: Pixels,
    bounds: Bounds<Pixels>,
    scroll: Point<Pixels>,
    placeholder: bool,
}

impl InputLayout {
    fn origin(&self) -> Point<Pixels> {
        self.bounds.origin - self.scroll
    }

    fn point_at(&self, index: usize) -> Point<Pixels> {
        if !self.placeholder
            && let Some(line) = self
                .lines
                .iter()
                .find(|line| index <= line.start + line.text.len())
        {
            let local = index.saturating_sub(line.start);
            if let Some(position) = line.text.position_for_index(local, self.line_height) {
                return position + point(px(0.), line.y);
            }
        }
        point(px(0.), px(0.))
    }

    fn index_at(&self, position: Point<Pixels>) -> usize {
        if self.placeholder || position.y < px(0.) {
            return 0;
        }
        if let Some(line) = self
            .lines
            .iter()
            .find(|line| position.y < line.y + line.text.size(self.line_height).height)
        {
            let local = point(position.x, position.y - line.y);
            let index = line
                .text
                .closest_index_for_position(local, self.line_height)
                .unwrap_or_else(|index| index);
            return line.start + index;
        }
        self.lines
            .last()
            .map_or(0, |line| line.start + line.text.len())
    }

    fn selection_bounds(&self, selection: Range<usize>) -> Vec<Bounds<Pixels>> {
        let mut result = Vec::new();
        if self.placeholder || selection.is_empty() {
            return result;
        }
        for (index, line) in self.lines.iter().enumerate() {
            let start = selection.start.saturating_sub(line.start);
            let end = selection.end.saturating_sub(line.start);
            let glyphs = &line.text.unwrapped_layout;
            let breaks = line
                .text
                .wrap_boundaries()
                .iter()
                .map(|boundary| glyphs.runs[boundary.run_ix].glyphs[boundary.glyph_ix].index);
            let mut last = 0;
            for (row, next) in breaks.chain([line.text.len()]).enumerate() {
                let a = start.max(last);
                let b = end.min(next);
                let selected_newline = index + 1 < self.lines.len()
                    && next == line.text.len()
                    && start <= next
                    && end > next;
                if a < b || selected_newline {
                    let baseline = self.origin() + point(px(0.), line.y + self.line_height * row);
                    let left = glyphs.x_for_index(a.min(next));
                    let right = glyphs.x_for_index(b);
                    let x = left.min(right) - glyphs.x_for_index(last);
                    let width =
                        (right - left).abs() + if selected_newline { px(5.) } else { px(0.) };
                    result.push(Bounds::new(
                        baseline + point(x, px(0.)),
                        size(width, self.line_height),
                    ));
                }
                last = next;
            }
        }
        result
    }
}

struct InputElement(Entity<TextInput>);

impl Element for InputElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<InputLayout>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let rows = if self.0.read(cx).multiline { 3. } else { 1. };
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = (window.line_height() * rows).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.0.read(cx);
        let style = window.text_style();
        let placeholder = input.content.is_empty();
        let text = if placeholder {
            input.placeholder.clone()
        } else if input.masked {
            mask_text(input.content.encode_utf16().count()).into()
        } else {
            input.content.as_str().into()
        };
        let run = TextRun {
            len: text.len(),
            font: style.font(),
            color: if placeholder {
                rgb(0xb8b4af).into()
            } else {
                style.color
            },
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let mut runs = Vec::with_capacity(3);
        if let Some(marked) = &input.marked {
            let start = input.display_offset(marked.start);
            let end = input.display_offset(marked.end);
            runs.push(TextRun {
                len: start,
                ..run.clone()
            });
            runs.push(TextRun {
                len: end - start,
                underline: Some(UnderlineStyle {
                    color: Some(run.color),
                    thickness: px(1.),
                    wavy: false,
                }),
                ..run.clone()
            });
            runs.push(TextRun {
                len: text.len() - end,
                ..run
            });
        } else {
            runs.push(run);
        }
        let wrap_width = input
            .multiline
            .then_some((bounds.size.width - px(2.)).max(px(1.)));
        let line_height = window.line_height();
        let mut start = 0;
        let mut y = px(0.);
        let mut layout = InputLayout {
            lines: window
                .text_system()
                .shape_text(
                    text,
                    style.font_size.to_pixels(window.rem_size()),
                    &runs,
                    wrap_width,
                    None,
                )
                .ok()?
                .into_iter()
                .map(|text| {
                    let line = LaidOutLine { start, y, text };
                    start += line.text.len() + 1; // `shape_text` excludes each terminating newline.
                    y += line.text.size(line_height).height;
                    line
                })
                .collect(),
            line_height,
            bounds,
            scroll: point(px(0.), px(0.)),
            placeholder,
        };
        let caret = layout.point_at(input.display_offset(input.caret));
        if !placeholder {
            layout.scroll = input.scroll;
        }
        if input.multiline {
            let last_scroll = (y - bounds.size.height).max(px(0.));
            let min = (caret.y + line_height - bounds.size.height).max(px(0.));
            layout.scroll.y = layout.scroll.y.max(min).min(caret.y).min(last_scroll);
        } else {
            let min = (caret.x + px(2.) - bounds.size.width).max(px(0.));
            layout.scroll.x = layout.scroll.x.max(min).min(caret.x);
        }
        Some(layout)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        layout: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let input = self.0.read(cx);
        let focus = input.focus.clone();
        let selected = input.selection();
        let selection = input.display_offset(selected.start)..input.display_offset(selected.end);
        let caret = input.display_offset(input.caret);
        window.handle_input(&focus, ElementInputHandler::new(bounds, self.0.clone()), cx);
        let Some(layout) = layout.take() else { return };
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for selection in layout.selection_bounds(selection.clone()) {
                window.paint_quad(fill(selection, rgba(0xcc7d5e57)));
            }
            for line in &layout.lines {
                let origin = layout.origin() + point(px(0.), line.y);
                let _ = line.text.paint(
                    origin,
                    layout.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            if focus.is_focused(window) && selection.is_empty() {
                let origin = layout.origin() + layout.point_at(caret);
                window.paint_quad(fill(
                    Bounds::new(origin, size(px(1.5), layout.line_height)),
                    rgb(ACCENT),
                ));
            }
        });
        self.0.update(cx, |input, _| {
            input.scroll = layout.scroll;
            input.layout = Some(layout);
        });
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TextInput {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let accessible_value = if self.masked {
            mask_text(self.content.encode_utf16().count())
        } else {
            self.content.clone()
        };
        let role = if self.masked {
            Role::PasswordInput
        } else if self.multiline {
            Role::MultilineTextInput
        } else {
            Role::TextInput
        };
        div()
            .id(ElementId::View(cx.entity().entity_id()))
            .role(role)
            .aria_label(self.placeholder.clone())
            .aria_value(accessible_value)
            .track_focus(&self.focus)
            .tab_index(0)
            .key_context("SisuTextInput")
            .cursor(CursorStyle::IBeam)
            .w_full()
            .min_w_0()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(rgb(0x57534f))
            .focus(|style| style.border_color(rgb(ACCENT)))
            .bg(rgb(0x262627))
            .text_color(rgb(0xf9f9f7))
            .text_size(px(14.))
            .line_height(px(21.))
            .on_action(cx.listener(|input, _: &Backspace, window, cx| {
                input.delete_in_direction(false, window, cx)
            }))
            .on_action(cx.listener(|input, _: &ForwardDelete, window, cx| {
                input.delete_in_direction(true, window, cx)
            }))
            .on_action(cx.listener(|input, _: &Left, window, cx| {
                input.move_horizontal(false, false, window, cx)
            }))
            .on_action(cx.listener(|input, _: &Right, window, cx| {
                input.move_horizontal(true, false, window, cx)
            }))
            .on_action(cx.listener(|input, _: &SelectLeft, window, cx| {
                input.move_horizontal(false, true, window, cx)
            }))
            .on_action(cx.listener(|input, _: &SelectRight, window, cx| {
                input.move_horizontal(true, true, window, cx)
            }))
            .on_action(cx.listener(|input, _: &Up, window, cx| {
                input.move_vertical(false, false, window, cx)
            }))
            .on_action(cx.listener(|input, _: &Down, window, cx| {
                input.move_vertical(true, false, window, cx)
            }))
            .on_action(cx.listener(|input, _: &SelectUp, window, cx| {
                input.move_vertical(false, true, window, cx)
            }))
            .on_action(cx.listener(|input, _: &SelectDown, window, cx| {
                input.move_vertical(true, true, window, cx)
            }))
            .on_action(cx.listener(|input, _: &LineStart, window, cx| {
                input.move_to_line_edge(false, window, cx)
            }))
            .on_action(cx.listener(|input, _: &LineEnd, window, cx| {
                input.move_to_line_edge(true, window, cx)
            }))
            .on_action(cx.listener(|input, _: &Newline, window, cx| {
                if input.multiline {
                    input.replace_text_in_range(None, "\n", window, cx);
                }
            }))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::paste_action))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::click))
            .on_mouse_move(cx.listener(Self::drag))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::release))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::release))
            .child(InputElement(cx.entity()))
    }
}
