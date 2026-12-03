use ratatui::buffer::Buffer;
use ratatui::layout::Position;
use ratatui::style::Modifier;
use ratatui::text::Span;

#[derive(Clone, Copy)]
pub(super) struct Selection {
    start: Position,
    end: Position,
}

impl Selection {
    pub(super) fn new(start: Position, end: Position) -> Self {
        if (start.y, start.x) <= (end.y, end.x) {
            Self { start, end }
        } else {
            Self {
                start: end,
                end: start,
            }
        }
    }

    pub(super) fn paint(self, buffer: &mut Buffer, mut text: Option<&mut String>) {
        let area = *buffer.area();
        if !area.contains(self.start) || !area.contains(self.end) {
            return;
        }

        let mut line = String::new();
        for row in self.start.y..=self.end.y {
            let left = if row == self.start.y {
                self.start.x
            } else {
                area.left()
            };
            let right = if row == self.end.y {
                self.end.x
            } else {
                area.right() - 1
            };
            let mut column = area.left();
            while column <= right {
                let cell = &mut buffer[(column, row)];
                let width = Span::raw(cell.symbol()).width().max(1) as u16;
                let next_column = column.saturating_add(width);
                if next_column > left {
                    if text.is_some() {
                        line.push_str(cell.symbol());
                    }
                    cell.modifier.toggle(Modifier::REVERSED);
                }
                column = next_column;
            }
            if let Some(text) = &mut text {
                if row != self.start.y {
                    text.push('\n');
                }
                text.push_str(line.trim_end_matches(' '));
                line.clear();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_drag_copies_visible_text_across_rows_and_wide_cells() {
        let mut screen = Buffer::with_lines(["  界字 A", "  /resume session-id   ", "  /status"]);
        let mut text = String::new();
        Selection::new(Position::new(8, 2), Position::new(3, 0))
            .paint(&mut screen, Some(&mut text));
        assert_eq!(text, "界字 A\n  /resume session-id\n  /status");
        assert!(screen[(2, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!screen[(1, 0)].modifier.contains(Modifier::REVERSED));
    }
}
