use std::collections::VecDeque;
use std::num::NonZeroU16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    Default,
    Idx(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MouseProtocolMode {
    #[default]
    None,
    Press,
    PressRelease,
    ButtonMotion,
    AnyMotion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MouseProtocolEncoding {
    #[default]
    Default,
    Utf8,
    Sgr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Attrs {
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
    fg: Color,
    bg: Color,
}

impl Default for Attrs {
    fn default() -> Self {
        Self {
            bold: false,
            dim: false,
            italic: false,
            underline: false,
            inverse: false,
            fg: Color::Default,
            bg: Color::Default,
        }
    }
}

#[derive(Clone, Debug)]
enum Glyph {
    Inline([u8; 4], u8),
    Cluster(std::sync::Arc<String>),
}

impl Glyph {
    fn new(ch: char) -> Self {
        let mut buf = [0; 4];
        let len = ch.encode_utf8(&mut buf).len();
        Self::Inline(buf, len as u8)
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Inline(bytes, len) => {
                std::str::from_utf8(&bytes[..*len as usize]).expect("encoded scalar")
            }
            Self::Cluster(text) => text.as_str(),
        }
    }

    fn push(&mut self, ch: char) {
        if let Self::Cluster(text) = self {
            std::sync::Arc::make_mut(text).push(ch);
        } else {
            let mut text = self.as_str().to_owned();
            text.push(ch);
            *self = Self::Cluster(std::sync::Arc::new(text));
        }
    }
}

#[derive(Clone, Debug)]
pub struct Cell {
    text: Glyph,
    wide: bool,
    continuation: bool,
    written: bool,
    attrs: Attrs,
}

impl Cell {
    fn blank(attrs: Attrs) -> Self {
        Self {
            text: Glyph::Inline([0; 4], 0),
            wide: false,
            continuation: false,
            written: false,
            attrs,
        }
    }

    pub fn is_padding(&self) -> bool {
        !self.written && !self.wide && !self.continuation
    }

    pub fn contents(&self) -> &str {
        self.text.as_str()
    }

    pub fn has_contents(&self) -> bool {
        !matches!(self.contents(), "" | " ")
    }

    pub fn is_wide(&self) -> bool {
        self.wide
    }

    pub fn is_wide_continuation(&self) -> bool {
        self.continuation
    }

    pub fn bold(&self) -> bool {
        self.attrs.bold
    }

    pub fn dim(&self) -> bool {
        self.attrs.dim
    }

    pub fn italic(&self) -> bool {
        self.attrs.italic
    }

    pub fn underline(&self) -> bool {
        self.attrs.underline
    }

    pub fn inverse(&self) -> bool {
        self.attrs.inverse
    }

    pub fn fgcolor(&self) -> Color {
        self.attrs.fg
    }

    pub fn bgcolor(&self) -> Color {
        self.attrs.bg
    }
}

#[derive(Clone)]
struct Row {
    cells: Vec<Cell>,
    wrapped: bool,
}

impl Row {
    fn new(cols: usize, attrs: Attrs) -> Self {
        Self {
            cells: vec![Cell::blank(attrs); cols],
            wrapped: false,
        }
    }

    fn is_blank(&self) -> bool {
        self.cells.iter().all(Cell::is_padding)
    }

    fn reset(&mut self, attrs: Attrs) {
        self.cells.fill(Cell::blank(attrs));
        self.wrapped = false;
    }
}

struct Grid {
    rows: usize,
    cols: usize,
    cells: Vec<Row>,
    row: usize,
    col: usize,
    pending_wrap: bool,
    scroll_top: usize,
    scroll_bottom: usize,
    saved: Option<(usize, usize, Attrs)>,
    attrs: Attrs,
    scrollback: VecDeque<Row>,
    scrollback_limit: usize,
    scrollback_pushed: usize,
    join_next: bool,
}

impl Grid {
    fn put_ascii_run(&mut self, mut text: &[u8], auto_wrap: bool) -> Option<char> {
        let mut last = None;
        while let Some((&first, rest)) = text.split_first() {
            if !self.join_next && !self.pending_wrap && self.col < self.cols {
                let row = &mut self.cells[self.row];
                let count = text.len().min(self.cols - self.col);
                let cells = &mut row.cells[self.col..self.col + count];
                let plain = cells
                    .iter()
                    .position(|cell| cell.wide || cell.continuation)
                    .unwrap_or(count);
                if plain > 0 {
                    if self.col == 0 {
                        row.wrapped = false;
                    }
                    for (cell, &byte) in cells[..plain].iter_mut().zip(text) {
                        *cell = Cell {
                            text: Glyph::Inline([byte, 0, 0, 0], 1),
                            wide: false,
                            continuation: false,
                            written: true,
                            attrs: self.attrs,
                        };
                    }
                    self.col += plain;
                    if self.col == self.cols {
                        self.pending_wrap = true;
                        self.col -= 1;
                    }
                    last = Some(char::from(text[plain - 1]));
                    text = &text[plain..];
                    continue;
                }
            }
            let ch = char::from(first);
            self.put_char(ch, auto_wrap);
            last = Some(ch);
            text = rest;
        }
        last
    }

    fn new(rows: usize, cols: usize, scrollback_limit: usize) -> Self {
        let attrs = Attrs::default();
        Self {
            rows,
            cols,
            cells: (0..rows).map(|_| Row::new(cols, attrs)).collect(),
            row: 0,
            col: 0,
            pending_wrap: false,
            scroll_top: 0,
            scroll_bottom: rows.saturating_sub(1),
            saved: None,
            attrs,
            scrollback: VecDeque::new(),
            scrollback_limit,
            scrollback_pushed: 0,
            join_next: false,
        }
    }

    fn blank_row(&self) -> Row {
        Row::new(self.cols, Attrs::default())
    }

    fn push_scrollback(&mut self, row: Row) -> bool {
        if self.scrollback_limit == 0 {
            return false;
        }
        self.scrollback.push_back(row);
        while self.scrollback.len() > self.scrollback_limit {
            self.scrollback.pop_front();
        }
        true
    }

    fn resize(&mut self, rows: usize, cols: usize, anchor: Option<usize>) -> Option<usize> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let mut anchor_out = anchor;
        if cols != self.cols {
            anchor_out = self.reflow_width(cols, rows, anchor);
            self.cols = cols;
            self.rows = rows;
        } else if rows != self.rows {
            self.resize_rows(rows);
            self.rows = rows;
            self.cols = cols;
        }
        self.row = self.row.min(rows - 1);
        self.col = self.col.min(cols - 1);
        self.scroll_top = 0;
        self.scroll_bottom = rows - 1;
        anchor_out
    }

    fn resize_rows(&mut self, rows: usize) {
        if rows < self.rows {
            while self.cells.len() > rows
                && self.cells.len() - 1 != self.row
                && self.cells.last().is_some_and(Row::is_blank)
            {
                self.cells.pop();
            }
            if self.cells.len() > rows {
                if self.row >= rows {
                    let count = self.cells.len() - rows;
                    let removed: Vec<Row> = self.cells.drain(..count).collect();
                    let mut pushed = 0usize;
                    for row in removed {
                        if self.push_scrollback(row) {
                            pushed += 1;
                        }
                    }
                    self.scrollback_pushed += pushed;
                    self.row = self.row.saturating_sub(count);
                } else {
                    let removed: Vec<Row> = self.cells.drain(rows..).collect();
                    let mut pushed = 0usize;
                    for row in removed {
                        if !row.is_blank() && self.push_scrollback(row) {
                            pushed += 1;
                        }
                    }
                    self.scrollback_pushed += pushed;
                }
            }
        } else if rows > self.rows {
            while self.cells.len() < rows {
                self.cells.push(Row::new(self.cols, Attrs::default()));
            }
        }
        self.rows = rows;
    }

    fn reflow_chunk_count(cells: &[Cell], new_cols: usize, has_wide: bool) -> usize {
        if cells.is_empty() {
            return 1;
        }
        if !has_wide {
            return cells.len().div_ceil(new_cols).max(1);
        }
        let mut pos = 0usize;
        let mut count = 0usize;
        while pos < cells.len() {
            let mut used = 0usize;
            while used < new_cols && pos < cells.len() {
                let cell = &cells[pos];
                if cell.continuation {
                    if used + 1 > new_cols {
                        break;
                    }
                    used += 1;
                    pos += 1;
                    continue;
                }
                if cell.wide && new_cols >= 2 {
                    let next_is_continuation = pos + 1 < cells.len() && cells[pos + 1].continuation;
                    let need = if next_is_continuation { 2 } else { 1 };
                    if used + need > new_cols {
                        break;
                    }
                    used += need;
                    pos += if next_is_continuation { 2 } else { 1 };
                } else {
                    if used + 1 > new_cols {
                        break;
                    }
                    used += 1;
                    pos += 1;
                }
            }
            if used == 0 {
                pos += 1;
                continue;
            }
            count += 1;
        }
        count.max(1)
    }

    fn reflow_width(
        &mut self,
        new_cols: usize,
        new_rows: usize,
        anchor: Option<usize>,
    ) -> Option<usize> {
        let old_cols = self.cols;
        if old_cols == 0 || new_cols == 0 || old_cols == new_cols || self.cells.is_empty() {
            self.cols = new_cols;
            return anchor;
        }
        let attrs = self.attrs;
        let old_scrollback_len = self.scrollback.len();
        let cursor_row_phys = old_scrollback_len + self.row.min(self.cells.len().saturating_sub(1));
        let cursor_col = self.col.min(old_cols.saturating_sub(1));
        let cursor_pending = self.pending_wrap;
        let old_rows: Vec<Row> = self
            .scrollback
            .drain(..)
            .chain(self.cells.drain(..))
            .collect();

        struct LogicalLine {
            cells: Vec<Cell>,
            cursor: Option<usize>,
            has_active: bool,
            has_wide: bool,
        }
        let mut lines: Vec<LogicalLine> = Vec::new();
        let mut current: Vec<Cell> = Vec::new();
        let mut line_cursor: Option<usize> = None;
        let mut line_active = false;
        let mut line_has_wide = false;
        let mut anchor_target: Option<(usize, usize)> = None;
        for (index, mut row) in old_rows.into_iter().enumerate() {
            let is_active = index >= old_scrollback_len;
            if is_active {
                line_active = true;
            }
            let line_index = lines.len();
            while row.cells.last().is_some_and(Cell::is_padding) {
                row.cells.pop();
            }
            if !row.wrapped && current.is_empty() {
                let has_wide = row.cells.iter().any(|cell| cell.wide || cell.continuation);
                let mut cells = row.cells;
                let cursor = if index == cursor_row_phys {
                    Some(cursor_col + usize::from(cursor_pending))
                } else {
                    None
                };
                if let Some(offset) = cursor {
                    if cells.len() < offset {
                        cells.extend((0..offset - cells.len()).map(|_| Cell::blank(attrs)));
                    }
                }
                if Some(index) == anchor {
                    anchor_target = Some((line_index, 0));
                }
                lines.push(LogicalLine {
                    cells,
                    cursor,
                    has_active: line_active,
                    has_wide,
                });
                line_active = false;
                continue;
            }
            let row_start = current.len();
            if index == cursor_row_phys {
                line_cursor = Some(row_start + cursor_col + usize::from(cursor_pending));
            }
            if Some(index) == anchor {
                anchor_target = Some((line_index, row_start));
            }
            if !line_has_wide {
                line_has_wide = row.cells.iter().any(|cell| cell.wide || cell.continuation);
            }
            current.extend(row.cells);
            if !row.wrapped {
                let cursor = line_cursor.take();
                if let Some(offset) = cursor {
                    if current.len() < offset {
                        current.extend((0..offset - current.len()).map(|_| Cell::blank(attrs)));
                    }
                }
                lines.push(LogicalLine {
                    cells: std::mem::take(&mut current),
                    cursor,
                    has_active: line_active,
                    has_wide: line_has_wide,
                });
                line_active = false;
                line_has_wide = false;
            }
        }
        if !current.is_empty() || line_cursor.is_some() || line_active {
            let cursor = line_cursor.take();
            if let Some(offset) = cursor {
                if current.len() < offset {
                    current.extend((0..offset - current.len()).map(|_| Cell::blank(attrs)));
                }
            }
            lines.push(LogicalLine {
                cells: std::mem::take(&mut current),
                cursor,
                has_active: line_active,
                has_wide: line_has_wide,
            });
        }

        let active_height = new_rows.max(1);
        let total_scrollback_rows: usize = lines
            .iter()
            .filter(|line| !line.has_active)
            .map(|line| Self::reflow_chunk_count(&line.cells, new_cols, line.has_wide))
            .sum();
        let mut scrollback_skip = total_scrollback_rows.saturating_sub(self.scrollback_limit);
        let mut scrollback_out: Vec<Row> = Vec::new();
        let mut active_out: Vec<Row> = Vec::new();
        let mut cursor_new: Option<(usize, usize, bool)> = None;
        let mut anchor_place: Option<(bool, usize)> = None;
        for (line_index, line) in lines.into_iter().enumerate() {
            let line_is_active = line.has_active;
            let has_wide = line.has_wide;
            let cells = line.cells;
            let total = cells.len();
            let line_cursor = line.cursor;
            let line_anchor = anchor_target.and_then(|(index, offset)| {
                if index == line_index {
                    Some(offset)
                } else {
                    None
                }
            });
            let mut skip_chunks = 0usize;
            if !line_is_active && scrollback_skip > 0 {
                let line_rows = Self::reflow_chunk_count(&cells, new_cols, has_wide);
                if scrollback_skip >= line_rows {
                    scrollback_skip -= line_rows;
                    if line_anchor.is_some() {
                        anchor_place = Some((false, 0));
                    }
                    continue;
                }
                skip_chunks = scrollback_skip;
                scrollback_skip = 0;
            }
            if total == 0 {
                let out_idx = if line_is_active {
                    active_out.len()
                } else {
                    scrollback_out.len()
                };
                let row = Row::new(new_cols, attrs);
                if line_is_active {
                    active_out.push(row);
                } else {
                    scrollback_out.push(row);
                }
                if let Some(offset) = line_cursor {
                    if offset == 0 {
                        cursor_new = Some((out_idx, 0, false));
                    }
                }
                if let Some(offset) = line_anchor {
                    if offset == 0 {
                        anchor_place = Some((line_is_active, out_idx));
                    }
                }
                continue;
            }
            if !has_wide {
                let mut iter = cells.into_iter();
                let mut pos = 0usize;
                if skip_chunks > 0 {
                    let skip_cells = (skip_chunks * new_cols).min(total);
                    for _ in 0..skip_cells {
                        let _ = iter.next();
                    }
                    if line_anchor.is_some_and(|offset| offset < skip_cells) {
                        anchor_place = Some((false, 0));
                    }
                    pos = skip_cells;
                }
                while pos < total {
                    let row_start = pos;
                    let count = (total - pos).min(new_cols);
                    let row_end = row_start + count;
                    let is_last = row_end == total;
                    let mut row_cells = Vec::with_capacity(new_cols);
                    row_cells.extend(iter.by_ref().take(count));
                    if !is_last {
                        for cell in &mut row_cells {
                            if cell.is_padding() {
                                cell.written = true;
                            }
                        }
                    }
                    row_cells.resize(new_cols, Cell::blank(attrs));
                    let out_idx = if line_is_active {
                        active_out.len()
                    } else {
                        scrollback_out.len()
                    };
                    let row = Row {
                        cells: row_cells,
                        wrapped: !is_last,
                    };
                    if line_is_active {
                        active_out.push(row);
                    } else {
                        scrollback_out.push(row);
                    }
                    if let Some(offset) = line_cursor {
                        if offset >= row_start
                            && (offset < row_end || (is_last && offset <= row_end))
                        {
                            let col = offset - row_start;
                            let (col, pending_wrap) = if col < new_cols {
                                (col, false)
                            } else {
                                (new_cols - 1, true)
                            };
                            cursor_new = Some((out_idx, col, pending_wrap));
                        }
                    }
                    if let Some(offset) = line_anchor {
                        if offset >= row_start
                            && (offset < row_end || (is_last && offset <= row_end))
                        {
                            anchor_place = Some((line_is_active, out_idx));
                        }
                    }
                    pos = row_end;
                }
                continue;
            }
            let mut iter = cells.into_iter().peekable();
            let mut pending: Option<Cell> = None;
            let mut pos = 0usize;
            while pos < total {
                let row_start = pos;
                let out_idx = if line_is_active {
                    active_out.len()
                } else {
                    scrollback_out.len()
                };
                let mut row_cells = vec![Cell::blank(attrs); new_cols];
                let mut used = 0usize;
                while used < new_cols {
                    let first = match pending.take() {
                        Some(cell) => cell,
                        None => match iter.next() {
                            Some(cell) => cell,
                            None => break,
                        },
                    };
                    if first.continuation {
                        if used + 1 > new_cols {
                            pending = Some(first);
                            break;
                        }
                        row_cells[used] = first;
                        used += 1;
                        pos += 1;
                        continue;
                    }
                    if first.wide && new_cols >= 2 {
                        let next_is_continuation =
                            iter.peek().is_some_and(Cell::is_wide_continuation);
                        let need = if next_is_continuation { 2 } else { 1 };
                        if used + need > new_cols {
                            pending = Some(first);
                            break;
                        }
                        row_cells[used] = first;
                        if next_is_continuation {
                            if let Some(continuation) = iter.next() {
                                row_cells[used + 1] = continuation;
                            }
                            pos += 2;
                            used += 2;
                        } else {
                            pos += 1;
                            used += 1;
                        }
                    } else {
                        if used + 1 > new_cols {
                            pending = Some(first);
                            break;
                        }
                        row_cells[used] = first;
                        used += 1;
                        pos += 1;
                    }
                }
                if used == 0 {
                    pos += 1;
                    continue;
                }
                let is_last = pos == total && pending.is_none();
                if skip_chunks > 0 {
                    skip_chunks -= 1;
                    if line_anchor.is_some_and(|offset| offset >= row_start && offset < pos) {
                        anchor_place = Some((false, 0));
                    }
                    continue;
                }
                if !is_last {
                    for cell in row_cells.iter_mut().take(used) {
                        if cell.is_padding() {
                            cell.written = true;
                        }
                    }
                }
                let row = Row {
                    cells: row_cells,
                    wrapped: !is_last,
                };
                if line_is_active {
                    active_out.push(row);
                } else {
                    scrollback_out.push(row);
                }
                if let Some(offset) = line_cursor {
                    if offset >= row_start && (offset < pos || (is_last && offset <= pos)) {
                        let col = offset - row_start;
                        let (col, pending_wrap) = if col < new_cols {
                            (col, false)
                        } else {
                            (new_cols - 1, true)
                        };
                        cursor_new = Some((out_idx, col, pending_wrap));
                    }
                }
                if let Some(offset) = line_anchor {
                    if offset >= row_start && (offset < pos || (is_last && offset <= pos)) {
                        anchor_place = Some((line_is_active, out_idx));
                    }
                }
            }
        }

        let scrollback_only_len = scrollback_out.len();
        while active_out.len() > active_height && active_out.last().is_some_and(Row::is_blank) {
            active_out.pop();
        }
        if active_out.len() > active_height {
            let excess = active_out.len() - active_height;
            let pushed: Vec<Row> = active_out.drain(..excess).collect();
            scrollback_out.extend(pushed);
            if let Some((row, _, _)) = cursor_new.as_mut() {
                *row = row.saturating_sub(excess);
            }
        }
        let mut drop_count = 0usize;
        if scrollback_out.len() > self.scrollback_limit {
            drop_count = scrollback_out.len() - self.scrollback_limit;
            scrollback_out.drain(..drop_count);
        }
        while active_out.len() < active_height {
            active_out.push(Row::new(new_cols, attrs));
        }
        self.scrollback = scrollback_out.into();
        self.cells = active_out;
        self.cols = new_cols;
        if let Some((row, col, pending_wrap)) = cursor_new {
            self.row = row.min(active_height - 1);
            self.col = col.min(new_cols - 1);
            self.pending_wrap = pending_wrap;
        } else {
            self.row = self.row.min(active_height - 1);
            self.col = 0;
            self.pending_wrap = false;
        }
        self.scrollback_pushed = 0;
        self.scroll_top = 0;
        self.scroll_bottom = active_height - 1;
        let combined_before_trim = match anchor_place {
            Some((true, index)) => scrollback_only_len + index,
            Some((false, index)) => index,
            None => return None,
        };
        Some(combined_before_trim.saturating_sub(drop_count))
    }

    fn hard_reset(&mut self) {
        let cols = self.cols;
        let attrs = Attrs::default();
        for row in &mut self.cells {
            *row = Row::new(cols, attrs);
        }
        self.row = 0;
        self.col = 0;
        self.pending_wrap = false;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows.saturating_sub(1);
        self.saved = None;
        self.attrs = attrs;
        self.scrollback.clear();
        self.scrollback_pushed = 0;
        self.join_next = false;
    }

    fn clear_all(&mut self) {
        let cols = self.cols;
        for row in &mut self.cells {
            *row = Row::new(cols, Attrs::default());
        }
        self.row = 0;
        self.col = 0;
        self.pending_wrap = false;
        self.join_next = false;
    }

    fn normalize(&mut self) {
        if self.scroll_top >= self.rows
            || self.scroll_bottom >= self.rows
            || self.scroll_top > self.scroll_bottom
        {
            self.scroll_top = 0;
            self.scroll_bottom = self.rows - 1;
        }
    }

    fn scroll_up(&mut self, count: usize) {
        self.normalize();
        let top = self.scroll_top;
        let bottom = self.scroll_bottom;
        for _ in 0..count.min(bottom - top + 1) {
            let removed = self.cells.remove(top);
            let reusable = if top == 0 && self.scrollback_limit != 0 {
                let oldest = if self.scrollback.len() == self.scrollback_limit {
                    self.scrollback.pop_front()
                } else {
                    None
                };
                self.scrollback.push_back(removed);
                self.scrollback_pushed += 1;
                oldest
            } else {
                Some(removed)
            };
            let blank = match reusable {
                Some(mut row) if row.cells.len() == self.cols => {
                    row.reset(Attrs::default());
                    row
                }
                _ => self.blank_row(),
            };
            self.cells.insert(bottom, blank);
        }
    }

    fn scroll_down(&mut self, count: usize) {
        self.normalize();
        let top = self.scroll_top;
        let bottom = self.scroll_bottom;
        for _ in 0..count.min(bottom - top + 1) {
            self.cells.remove(bottom);
            self.cells.insert(top, self.blank_row());
        }
    }

    fn linefeed(&mut self) {
        self.pending_wrap = false;
        if self.scroll_top <= self.row && self.row <= self.scroll_bottom {
            if self.row == self.scroll_bottom {
                self.scroll_up(1);
            } else if self.row + 1 < self.rows {
                self.row += 1;
            }
        }
    }

    fn reverse_index(&mut self) {
        self.pending_wrap = false;
        if self.row == self.scroll_top {
            self.scroll_down(1);
        } else {
            self.row = self.row.saturating_sub(1);
        }
    }

    fn clear_cells(&mut self, row: usize, from: usize, to: usize) {
        if row >= self.rows {
            return;
        }
        let cols = self.cols;
        if cols == 0 {
            return;
        }
        let last = to.min(cols - 1);
        let first = from.min(cols - 1);
        if first > last {
            return;
        }
        let row = &mut self.cells[row];
        let left = first - usize::from(first != 0 && row.cells[first].continuation);
        let right = last + usize::from(last + 1 < cols && row.cells[last].wide);
        row.cells[left..=right].fill(Cell::blank(self.attrs));
        if last == cols - 1 {
            row.wrapped = false;
        }
    }

    fn erase_display(&mut self, mode: usize) {
        match mode {
            0 => {
                self.clear_cells(self.row, self.col, self.cols.saturating_sub(1));
                for r in self.row + 1..self.rows {
                    self.cells[r] = self.blank_row();
                }
            }
            1 => {
                for r in 0..self.row {
                    self.cells[r] = self.blank_row();
                }
                self.clear_cells(self.row, 0, self.col);
            }
            2 => {
                let cols = self.cols;
                for row in &mut self.cells {
                    *row = Row::new(cols, Attrs::default());
                }
            }
            3 => {
                self.scrollback.clear();
                self.scrollback_pushed = 0;
            }
            _ => {}
        }
        if mode != 3 {
            self.pending_wrap = false;
        }
    }

    fn erase_line(&mut self, mode: usize) {
        match mode {
            0 => self.clear_cells(self.row, self.col, self.cols.saturating_sub(1)),
            1 => self.clear_cells(self.row, 0, self.col),
            2 => self.clear_cells(self.row, 0, self.cols.saturating_sub(1)),
            _ => {}
        }
        if mode == 2 {
            if let Some(row) = self.cells.get_mut(self.row) {
                row.wrapped = false;
            }
        }
        self.pending_wrap = false;
    }

    fn clear_wide_cell(&mut self, row: usize, col: usize, blank: Attrs) {
        let Some(r) = self.cells.get_mut(row) else {
            return;
        };
        let Some((wide, continuation)) = r.cells.get(col).map(|c| (c.wide, c.continuation)) else {
            return;
        };
        if wide {
            if let Some(next) = r.cells.get_mut(col + 1) {
                if next.continuation {
                    *next = Cell::blank(blank);
                }
            }
        }
        if continuation && col > 0 {
            if let Some(prev) = r.cells.get_mut(col - 1) {
                if prev.wide {
                    *prev = Cell::blank(blank);
                }
            }
        }
    }

    fn previous_cell_position(&self) -> Option<(usize, usize)> {
        if self.cells.is_empty() || self.cols == 0 {
            return None;
        }
        let mut row = self.row.min(self.rows.saturating_sub(1));
        let mut col = if self.pending_wrap {
            self.col.min(self.cols - 1)
        } else if self.col > 0 {
            self.col - 1
        } else if row > 0 {
            row -= 1;
            self.cols - 1
        } else {
            return None;
        };
        loop {
            let cell = self.cells.get(row).and_then(|r| r.cells.get(col))?;
            if cell.continuation {
                if col > 0 {
                    col -= 1;
                    continue;
                }
                if row > 0 {
                    row -= 1;
                    col = self.cols - 1;
                    continue;
                }
                return None;
            }
            return Some((row, col));
        }
    }

    fn attach_previous(&mut self, ch: char) -> bool {
        let Some((row, col)) = self.previous_cell_position() else {
            return false;
        };
        if let Some(cell) = self.cells.get_mut(row).and_then(|r| r.cells.get_mut(col)) {
            cell.text.push(ch);
            true
        } else {
            false
        }
    }

    fn put_char(&mut self, ch: char, auto_wrap: bool) {
        if self.join_next {
            self.join_next = false;
            if self.attach_previous(ch) {
                return;
            }
        }
        if ch == '\u{200d}' {
            if self.attach_previous(ch) {
                self.join_next = true;
            }
            return;
        }
        let width = char_width(ch);
        if width == 0 {
            self.attach_previous(ch);
            return;
        }
        if self.pending_wrap {
            if auto_wrap {
                let row = self.row.min(self.rows.saturating_sub(1));
                if let Some(r) = self.cells.get_mut(row) {
                    r.wrapped = true;
                }
                self.linefeed();
                self.col = 0;
            } else {
                self.col = self.cols.saturating_sub(1);
            }
            self.pending_wrap = false;
        }
        if width > 1 && self.col + width > self.cols && self.col > 0 {
            if auto_wrap {
                let row = self.row.min(self.rows.saturating_sub(1));
                if let Some(r) = self.cells.get_mut(row) {
                    r.wrapped = true;
                }
                self.linefeed();
                self.col = 0;
            } else {
                self.col = self.cols.saturating_sub(width);
            }
        }
        if self.row >= self.rows {
            self.row = self.rows.saturating_sub(1);
        }
        if self.col >= self.cols {
            self.col = self.cols.saturating_sub(1);
        }
        let attrs = self.attrs;
        let row_index = self.row;
        let col = self.col;
        if col == 0 {
            if let Some(row) = self.cells.get_mut(row_index) {
                row.wrapped = false;
            }
        }
        self.clear_wide_cell(row_index, col, attrs);
        if width > 1 && col + 1 < self.cols {
            self.clear_wide_cell(row_index, col + 1, attrs);
        }
        if let Some(row) = self.cells.get_mut(row_index) {
            if let Some(cell) = row.cells.get_mut(col) {
                *cell = Cell {
                    text: Glyph::new(ch),
                    wide: width > 1,
                    continuation: false,
                    written: true,
                    attrs,
                };
            }
            if width > 1 {
                if let Some(cell) = row.cells.get_mut(col + 1) {
                    *cell = Cell {
                        text: Glyph::Inline([0; 4], 0),
                        wide: false,
                        continuation: true,
                        written: false,
                        attrs,
                    };
                }
            }
        }
        if col + width >= self.cols {
            self.col = self.cols.saturating_sub(1);
            self.pending_wrap = true;
        } else {
            self.col += width;
        }
    }

    fn insert_lines(&mut self, count: usize) {
        self.normalize();
        if self.row < self.scroll_top || self.row > self.scroll_bottom {
            return;
        }
        let bottom = self.scroll_bottom;
        for _ in 0..count.min(bottom - self.row + 1) {
            self.cells.remove(bottom);
            self.cells.insert(self.row, self.blank_row());
        }
    }

    fn delete_lines(&mut self, count: usize) {
        self.normalize();
        if self.row < self.scroll_top || self.row > self.scroll_bottom {
            return;
        }
        let bottom = self.scroll_bottom;
        for _ in 0..count.min(bottom - self.row + 1) {
            self.cells.remove(self.row);
            self.cells.insert(bottom, self.blank_row());
        }
    }

    fn insert_chars(&mut self, count: usize) {
        let cols = self.cols;
        let blank = self.attrs;
        if let Some(row) = self.cells.get_mut(self.row) {
            let col = self.col.min(cols);
            let count = count.min(cols.saturating_sub(col));
            if col > 0
                && col < row.cells.len()
                && row.cells[col - 1].wide
                && row.cells[col].continuation
            {
                row.cells[col - 1] = Cell::blank(blank);
                row.cells[col] = Cell::blank(blank);
            }
            let new_len = cols - count;
            if new_len > 0 && new_len <= row.cells.len() && row.cells[new_len - 1].wide {
                row.cells[new_len - 1] = Cell::blank(blank);
            }
            if new_len < row.cells.len() && row.cells[new_len].continuation {
                row.cells[new_len] = Cell::blank(blank);
            }
            row.cells.truncate(new_len);
            for _ in 0..count {
                row.cells.insert(col, Cell::blank(blank));
            }
            row.wrapped = false;
        }
    }

    fn delete_chars(&mut self, count: usize) {
        let cols = self.cols;
        let blank = self.attrs;
        if let Some(row) = self.cells.get_mut(self.row) {
            let col = self.col.min(cols);
            let count = count.min(cols.saturating_sub(col));
            if col > 0 && col < row.cells.len() && row.cells[col - 1].wide {
                row.cells[col - 1] = Cell::blank(blank);
            }
            let right = col + count;
            if right < row.cells.len() && row.cells[right].continuation {
                row.cells[right] = Cell::blank(blank);
            }
            for _ in 0..count {
                if col < row.cells.len() {
                    row.cells.remove(col);
                }
            }
            while row.cells.len() < cols {
                row.cells.push(Cell::blank(blank));
            }
            row.wrapped = false;
        }
    }

    fn save_cursor(&mut self) {
        self.saved = Some((self.row, self.col, self.attrs));
    }

    fn restore_cursor(&mut self) {
        if let Some((row, col, attrs)) = self.saved {
            self.row = row.min(self.rows.saturating_sub(1));
            self.col = col.min(self.cols.saturating_sub(1));
            self.attrs = attrs;
            self.pending_wrap = false;
        }
    }
}

pub struct Screen {
    rows: u16,
    cols: u16,
    main: Grid,
    alt: Grid,
    alt_active: bool,
    content_version: u64,
    scrollback_offset: usize,
    cursor_visible: bool,
    application_cursor: bool,
    alternate_scroll: bool,
    bracketed_paste: bool,
    mouse_mode: MouseProtocolMode,
    mouse_encoding: MouseProtocolEncoding,
    auto_wrap: bool,
}

impl Screen {
    fn new(rows: usize, cols: usize, scrollback: usize) -> Self {
        Self {
            rows: rows as u16,
            cols: cols as u16,
            main: Grid::new(rows, cols, scrollback),
            alt: Grid::new(rows, cols, 0),
            alt_active: false,
            content_version: 0,
            scrollback_offset: 0,
            cursor_visible: true,
            application_cursor: false,
            alternate_scroll: true,
            bracketed_paste: false,
            mouse_mode: MouseProtocolMode::None,
            mouse_encoding: MouseProtocolEncoding::Default,
            auto_wrap: true,
        }
    }

    fn grid(&self) -> &Grid {
        if self.alt_active {
            &self.alt
        } else {
            &self.main
        }
    }

    fn grid_mut(&mut self) -> &mut Grid {
        if self.alt_active {
            &mut self.alt
        } else {
            &mut self.main
        }
    }

    pub fn content_version(&self) -> u64 {
        self.content_version
    }

    pub fn size(&self) -> (NonZeroU16, NonZeroU16) {
        (
            NonZeroU16::new(self.rows.max(1)).unwrap_or(NonZeroU16::MIN),
            NonZeroU16::new(self.cols.max(1)).unwrap_or(NonZeroU16::MIN),
        )
    }

    fn visible_row(&self, row: u16) -> Option<&Row> {
        let row = row as usize;
        if self.alt_active {
            return self.alt.cells.get(row);
        }
        let offset = self.scrollback_offset.min(self.main.scrollback.len());
        if offset > 0 && row < offset {
            let index = self.main.scrollback.len() - offset + row;
            return self.main.scrollback.get(index);
        }
        self.main.cells.get(row - offset)
    }

    pub fn cell(&self, row: u16, col: u16) -> Option<&Cell> {
        self.visible_row(row)?.cells.get(col as usize)
    }

    pub(crate) fn visible_cells(&self, row: u16) -> Option<&[Cell]> {
        Some(&self.visible_row(row)?.cells)
    }

    pub fn row_wrapped(&self, row: u16) -> bool {
        self.visible_row(row).is_some_and(|row| row.wrapped)
    }

    pub fn cursor_position(&self) -> (u16, u16) {
        let grid = self.grid();
        (grid.row as u16, grid.col as u16)
    }

    pub fn scrollback(&self) -> usize {
        if self.alt_active {
            0
        } else {
            self.scrollback_offset
        }
    }

    pub fn scrollback_len(&self) -> usize {
        if self.alt_active {
            0
        } else {
            self.main.scrollback.len()
        }
    }

    pub fn set_scrollback(&mut self, rows: usize) {
        if self.alt_active {
            self.scrollback_offset = 0;
            return;
        }
        self.scrollback_offset = rows.min(self.main.scrollback.len());
        self.main.scrollback_pushed = 0;
    }

    pub fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    pub fn application_cursor(&self) -> bool {
        self.application_cursor
    }

    pub fn alternate_scroll(&self) -> bool {
        self.alt_active && self.alternate_scroll
    }

    pub fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    pub fn alternate_screen(&self) -> bool {
        self.alt_active
    }

    pub fn mouse_protocol_mode(&self) -> MouseProtocolMode {
        self.mouse_mode
    }

    pub fn mouse_protocol_encoding(&self) -> MouseProtocolEncoding {
        self.mouse_encoding
    }

    fn row_text(&self, row: u16, from: u16, to: u16) -> String {
        let Some(r) = self.visible_row(row) else {
            return String::new();
        };
        let max = r.cells.len().saturating_sub(1) as u16;
        let to = to.min(max);
        let mut out = String::new();
        let mut pending_padding = 0usize;
        for col in from..=to {
            let Some(cell) = r.cells.get(col as usize) else {
                continue;
            };
            if cell.continuation {
                continue;
            }
            if cell.has_contents() {
                if pending_padding > 0 {
                    out.push_str(&" ".repeat(pending_padding));
                    pending_padding = 0;
                }
                out.push_str(cell.contents());
            } else if cell.is_padding() {
                pending_padding += 1;
            } else {
                if pending_padding > 0 {
                    out.push_str(&" ".repeat(pending_padding));
                    pending_padding = 0;
                }
                out.push(' ');
            }
        }
        out
    }

    #[cfg(test)]
    pub fn contents(&self) -> String {
        let mut out = String::new();
        for row in 0..self.rows {
            let text = self.row_text(row, 0, self.cols.saturating_sub(1));
            out.push_str(text.trim_end());
            out.push('\n');
        }
        while out.ends_with('\n') {
            out.pop();
        }
        out
    }

    pub fn readable_history_text(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        let mut current = String::new();
        let consume = |row: &Row, lines: &mut Vec<String>, current: &mut String| {
            let last = row.cells.len().saturating_sub(1) as u16;
            let text = row_text_padding_of(row, 0, last);
            if row.wrapped {
                current.push_str(&text);
            } else {
                current.push_str(text.trim_end());
                lines.push(std::mem::take(current));
            }
        };
        for row in self.main.scrollback.iter().chain(self.main.cells.iter()) {
            consume(row, &mut lines, &mut current);
        }
        if !current.is_empty() {
            lines.push(current.trim_end().to_string());
            current.clear();
        }
        if self.alt_active {
            for row in &self.alt.cells {
                consume(row, &mut lines, &mut current);
            }
            if !current.is_empty() {
                lines.push(current.trim_end().to_string());
            }
        }
        while lines.last().is_some_and(|line| line.is_empty()) {
            lines.pop();
        }
        let mut out = String::new();
        for line in lines {
            out.push_str(&line);
            out.push_str("\r\n");
        }
        out
    }

    pub fn search_lines_snapshot(&self) -> Vec<(String, Vec<(usize, usize)>)> {
        fn consume(
            row: &Row,
            index: usize,
            logical_start: usize,
            width: usize,
            text: &mut String,
            columns: &mut Vec<(usize, usize)>,
        ) {
            let row_offset = index - logical_start;
            let base = row_offset * width;
            let mut pending_padding = 0usize;
            for (col, cell) in row.cells.iter().enumerate() {
                if cell.continuation {
                    continue;
                }
                if cell.has_contents() {
                    pending_padding = 0;
                    let end = if cell.wide { col + 1 } else { col };
                    for character in cell.text.as_str().chars() {
                        text.push(character);
                        columns.push((base + col, base + end));
                    }
                } else if cell.is_padding() {
                    text.push(' ');
                    columns.push((base + col, base + col));
                    pending_padding += 1;
                } else {
                    pending_padding = 0;
                    text.push(' ');
                    columns.push((base + col, base + col));
                }
            }
            for _ in 0..pending_padding {
                text.pop();
                columns.pop();
            }
        }
        let scrollback = if self.alt_active {
            0
        } else {
            self.main.scrollback.len()
        };
        let active_rows = if self.alt_active {
            self.alt.cells.len()
        } else {
            self.main.cells.len()
        };
        let total = scrollback + active_rows;
        let width = self.cols as usize;
        let mut result: Vec<(String, Vec<(usize, usize)>)> =
            vec![(String::new(), Vec::new()); total];
        let mut index = 0usize;
        let mut logical_start = 0usize;
        let mut text = String::new();
        let mut columns: Vec<(usize, usize)> = Vec::new();
        for row in self.main.scrollback.iter().take(scrollback) {
            consume(row, index, logical_start, width, &mut text, &mut columns);
            index += 1;
            if !row.wrapped {
                result[logical_start] = (std::mem::take(&mut text), std::mem::take(&mut columns));
                logical_start = index;
            }
        }
        let active: &[Row] = if self.alt_active {
            &self.alt.cells
        } else {
            &self.main.cells
        };
        for row in active {
            consume(row, index, logical_start, width, &mut text, &mut columns);
            index += 1;
            if !row.wrapped {
                result[logical_start] = (std::mem::take(&mut text), std::mem::take(&mut columns));
                logical_start = index;
            }
        }
        if !text.is_empty() || !columns.is_empty() {
            result[logical_start] = (text, columns);
        }
        result
    }

    pub fn contents_live(&self) -> String {
        let grid = self.grid();
        let mut out = String::new();
        for row in &grid.cells {
            out.push_str(row_text_of(row, 0, self.cols.saturating_sub(1)).trim_end());
            out.push('\n');
        }
        while out.ends_with('\n') {
            out.pop();
        }
        out
    }

    fn sync_scrollback(&mut self) {
        let pushed = self.main.scrollback_pushed;
        self.main.scrollback_pushed = 0;
        if !self.alt_active && self.scrollback_offset > 0 && pushed > 0 {
            self.scrollback_offset =
                (self.scrollback_offset + pushed).min(self.main.scrollback.len());
        }
    }

    pub fn contents_between(&self, r1: u16, c1: u16, r2: u16, c2: u16) -> String {
        let mut out = String::new();
        let last = r2.min(self.rows.saturating_sub(1));
        for row in r1..=last {
            let from = if row == r1 { c1 } else { 0 };
            let to = if row == r2 {
                c2
            } else {
                self.cols.saturating_sub(1)
            };
            let text = self.row_text(row, from, to);
            if row < last && self.row_wrapped(row) {
                out.push_str(&text);
            } else {
                out.push_str(text.trim_end());
            }
            if row < last && !self.row_wrapped(row) {
                out.push('\n');
            }
        }
        out
    }
}

pub struct Parser {
    screen: Screen,
    state: State,
    params: Vec<u32>,
    private: u8,
    intermediates: Vec<u8>,
    pending_utf8: Vec<u8>,
    param_started: bool,
    last_printed: Option<char>,
    responses: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    Osc,
    OscEsc,
    String,
    StringEsc,
}

impl Parser {
    pub fn new(rows: NonZeroU16, cols: NonZeroU16, scrollback: usize) -> Self {
        Self {
            screen: Screen::new(rows.get() as usize, cols.get() as usize, scrollback),
            state: State::Ground,
            params: Vec::new(),
            private: 0,
            intermediates: Vec::new(),
            pending_utf8: Vec::new(),
            param_started: false,
            last_printed: None,
            responses: Vec::new(),
        }
    }

    pub fn screen(&self) -> &Screen {
        &self.screen
    }

    pub fn screen_mut(&mut self) -> &mut Screen {
        &mut self.screen
    }
    pub fn set_size(&mut self, rows: NonZeroU16, cols: NonZeroU16) {
        let rows = rows.get() as usize;
        let cols = cols.get() as usize;
        if rows == self.screen.rows as usize && cols == self.screen.cols as usize {
            return;
        }
        self.screen.rows = rows as u16;
        self.screen.cols = cols as u16;
        let old_offset = self.screen.scrollback_offset;
        let old_scrollback_len = self.screen.main.scrollback.len();
        let anchor = if old_offset > 0 {
            Some(old_scrollback_len.saturating_sub(old_offset))
        } else {
            None
        };
        let new_anchor = self.screen.main.resize(rows, cols, anchor);
        self.screen.alt.resize(rows, cols, None);
        self.screen.scrollback_offset = if old_offset > 0 {
            match new_anchor {
                Some(index) => self.screen.main.scrollback.len().saturating_sub(index),
                None => old_offset.min(self.screen.main.scrollback.len()),
            }
        } else {
            0
        };
        self.screen.main.scrollback_pushed = 0;
        self.screen.content_version = self.screen.content_version.wrapping_add(1);
    }

    pub fn process(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.screen.content_version = self.screen.content_version.wrapping_add(1);
        }
        let mut input = bytes;
        while let Some((&first, rest)) = input.split_first() {
            if matches!(self.state, State::Ground)
                && self.pending_utf8.is_empty()
                && first >= 32
                && first != 127
            {
                let end = input
                    .iter()
                    .position(|&byte| byte < 32 || byte == 127)
                    .unwrap_or(input.len());
                let run = &input[..end];
                let valid = match std::str::from_utf8(run) {
                    Ok(text) => text,
                    Err(err) => std::str::from_utf8(&run[..err.valid_up_to()]).unwrap(),
                };
                if valid.is_ascii() {
                    let wrap = self.screen.auto_wrap;
                    if let Some(last) = self.screen.grid_mut().put_ascii_run(valid.as_bytes(), wrap)
                    {
                        self.last_printed = Some(last);
                    }
                } else {
                    for ch in valid.chars() {
                        self.print_char(ch);
                    }
                }
                for &byte in &run[valid.len()..] {
                    self.feed(byte);
                }
                input = &input[end..];
            } else {
                self.feed(first);
                input = rest;
            }
        }
        self.screen.sync_scrollback();
    }

    pub fn replay_history(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let rows = NonZeroU16::new(self.screen.rows).unwrap_or(NonZeroU16::MIN);
        let cols = NonZeroU16::new(self.screen.cols).unwrap_or(NonZeroU16::MIN);
        let mut replay = Parser::new(rows, cols, self.screen.main.scrollback_limit);
        replay.process(bytes);
        let text = replay.screen().readable_history_text();
        self.reset_terminal();
        if !text.is_empty() {
            self.process(text.as_bytes());
        }
    }

    pub fn take_responses(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.responses)
    }

    fn feed(&mut self, byte: u8) {
        match self.state {
            State::Ground => self.ground(byte),
            State::Escape => self.escape(byte),
            State::EscapeIntermediate => {
                if (0x20..=0x2f).contains(&byte) {
                    self.intermediates.push(byte);
                } else {
                    self.state = State::Ground;
                }
            }
            State::Csi => self.csi(byte),
            State::Osc => match byte {
                0x07 => self.state = State::Ground,
                0x1b => self.state = State::OscEsc,
                _ => {}
            },
            State::OscEsc => {
                self.state = if byte == b'\\' {
                    State::Ground
                } else {
                    State::Osc
                };
            }
            State::String => {
                if byte == 0x1b {
                    self.state = State::StringEsc;
                }
            }
            State::StringEsc => {
                self.state = if byte == b'\\' {
                    State::Ground
                } else {
                    State::String
                };
            }
        }
    }

    fn ground(&mut self, byte: u8) {
        if byte == 0x1b {
            self.flush_utf8();
            self.state = State::Escape;
            self.intermediates.clear();
            return;
        }
        if byte < 0x20 || byte == 0x7f {
            self.flush_utf8();
            match byte {
                b'\r' => {
                    self.screen.grid_mut().col = 0;
                    self.screen.grid_mut().pending_wrap = false;
                }
                b'\n' | 0x0b | 0x0c => self.screen.grid_mut().linefeed(),
                0x08 => {
                    let grid = self.screen.grid_mut();
                    grid.pending_wrap = false;
                    grid.col = grid.col.saturating_sub(1);
                }
                b'\t' => {
                    let grid = self.screen.grid_mut();
                    grid.pending_wrap = false;
                    let next = (grid.col / 8 + 1) * 8;
                    grid.col = next.min(grid.cols.saturating_sub(1));
                }
                _ => {}
            }
            return;
        }
        if byte >= 0x80 {
            self.pending_utf8.push(byte);
            self.decode_utf8();
            return;
        }
        self.flush_utf8();
        self.print_ascii(byte as char);
    }

    fn flush_utf8(&mut self) {
        if !self.pending_utf8.is_empty() {
            let text = String::from_utf8_lossy(&self.pending_utf8).into_owned();
            self.pending_utf8.clear();
            for ch in text.chars() {
                self.print_char(ch);
            }
        }
    }

    fn decode_utf8(&mut self) {
        loop {
            match std::str::from_utf8(&self.pending_utf8) {
                Ok(text) => {
                    let text = text.to_string();
                    self.pending_utf8.clear();
                    for ch in text.chars() {
                        self.print_char(ch);
                    }
                    break;
                }
                Err(err) => {
                    let valid = err.valid_up_to();
                    if valid > 0 {
                        let text =
                            String::from_utf8_lossy(&self.pending_utf8[..valid]).into_owned();
                        self.pending_utf8.drain(..valid);
                        for ch in text.chars() {
                            self.print_char(ch);
                        }
                    }
                    if err.error_len().is_none() {
                        break;
                    }
                    self.pending_utf8.remove(0);
                    self.print_char('\u{fffd}');
                }
            }
        }
    }

    fn print_ascii(&mut self, ch: char) {
        self.print_char(ch);
    }

    fn print_char(&mut self, ch: char) {
        let wrap = self.screen.auto_wrap;
        if !is_zero_width(ch as u32) {
            self.last_printed = Some(ch);
        }
        if self.screen.alt_active {
            self.screen.alt.put_char(ch, wrap);
        } else {
            self.screen.main.put_char(ch, wrap);
        }
    }

    fn csi(&mut self, byte: u8) {
        match byte {
            b'0'..=b'9' => {
                if self.params.is_empty() {
                    self.params.push(0);
                }
                let digit = (byte - b'0') as u32;
                if self.param_started {
                    let value = self.params.last_mut().unwrap();
                    *value = value.saturating_mul(10).saturating_add(digit);
                } else {
                    *self.params.last_mut().unwrap() = digit;
                    self.param_started = true;
                }
            }
            b';' => {
                if self.params.is_empty() {
                    self.params.push(0);
                }
                self.params.push(0);
                self.param_started = false;
            }
            b'?' | b'>' | b'!' => self.private = byte,
            b' '..=b'/' => self.intermediates.push(byte),
            0x40..=0x7e => {
                let mut params = std::mem::take(&mut self.params);
                let private = self.private;
                self.private = 0;
                self.intermediates.clear();
                self.param_started = false;
                self.state = State::Ground;
                self.dispatch_csi(
                    byte as char,
                    if params.is_empty() { &[0] } else { &params },
                    private,
                );
                params.clear();
                self.params = params;
            }
            _ => {}
        }
    }

    fn dispatch_csi(&mut self, command: char, params: &[u32], private: u8) {
        let p = |index: usize, default: u32| -> u32 {
            params
                .get(index)
                .copied()
                .filter(|value| *value > 0)
                .unwrap_or(default)
        };
        if private == b'?' {
            let enable = command == 'h';
            if command == 'h' || command == 'l' {
                for &param in params {
                    self.set_private_mode(param, enable);
                }
            }
            return;
        }
        if private == b'>' || private == b'!' {
            return;
        }
        match command {
            'A' => {
                let n = p(0, 1) as usize;
                let grid = self.screen.grid_mut();
                grid.row = grid.row.saturating_sub(n);
                grid.pending_wrap = false;
            }
            'B' | 'e' => {
                let n = p(0, 1) as usize;
                let grid = self.screen.grid_mut();
                grid.row = (grid.row + n).min(grid.rows.saturating_sub(1));
                grid.pending_wrap = false;
            }
            'C' | 'a' => {
                let n = p(0, 1) as usize;
                let grid = self.screen.grid_mut();
                grid.col = (grid.col + n).min(grid.cols.saturating_sub(1));
                grid.pending_wrap = false;
            }
            'D' => {
                let n = p(0, 1) as usize;
                let grid = self.screen.grid_mut();
                grid.col = grid.col.saturating_sub(n);
                grid.pending_wrap = false;
            }
            'E' => {
                let n = p(0, 1) as usize;
                let grid = self.screen.grid_mut();
                grid.row = (grid.row + n).min(grid.rows.saturating_sub(1));
                grid.col = 0;
                grid.pending_wrap = false;
            }
            'F' => {
                let n = p(0, 1) as usize;
                let grid = self.screen.grid_mut();
                grid.row = grid.row.saturating_sub(n);
                grid.col = 0;
                grid.pending_wrap = false;
            }
            'G' | '`' => {
                let n = p(0, 1) as usize;
                let grid = self.screen.grid_mut();
                grid.col = n.saturating_sub(1).min(grid.cols.saturating_sub(1));
                grid.pending_wrap = false;
            }
            'd' => {
                let n = p(0, 1) as usize;
                let grid = self.screen.grid_mut();
                grid.row = n.saturating_sub(1).min(grid.rows.saturating_sub(1));
                grid.pending_wrap = false;
            }
            'H' | 'f' => {
                let row = p(0, 1) as usize;
                let col = p(1, 1) as usize;
                let grid = self.screen.grid_mut();
                grid.row = row.saturating_sub(1).min(grid.rows.saturating_sub(1));
                grid.col = col.saturating_sub(1).min(grid.cols.saturating_sub(1));
                grid.pending_wrap = false;
            }
            'J' => self.screen.grid_mut().erase_display(p(0, 0) as usize),
            'K' => self.screen.grid_mut().erase_line(p(0, 0) as usize),
            'X' => {
                let n = p(0, 1) as usize;
                let grid = self.screen.grid_mut();
                let col = grid.col.min(grid.cols.saturating_sub(1));
                grid.clear_cells(grid.row, col, col.saturating_add(n).saturating_sub(1));
            }
            'L' => self.screen.grid_mut().insert_lines(p(0, 1) as usize),
            'M' => self.screen.grid_mut().delete_lines(p(0, 1) as usize),
            '@' => self.screen.grid_mut().insert_chars(p(0, 1) as usize),
            'P' => self.screen.grid_mut().delete_chars(p(0, 1) as usize),
            'S' => self.screen.grid_mut().scroll_up(p(0, 1) as usize),
            'T' => self.screen.grid_mut().scroll_down(p(0, 1) as usize),
            'r' => {
                let top = p(0, 1) as usize;
                let bottom = if params.len() > 1 && params[1] > 0 {
                    params[1] as usize
                } else {
                    self.screen.rows as usize
                };
                let grid = self.screen.grid_mut();
                if top >= 1 && bottom <= grid.rows && top < bottom {
                    grid.scroll_top = top - 1;
                    grid.scroll_bottom = bottom - 1;
                    grid.row = 0;
                    grid.col = 0;
                    grid.pending_wrap = false;
                }
            }
            'b' => {
                let count = p(0, 1) as usize;
                if let Some(ch) = self.last_printed {
                    for _ in 0..count {
                        self.print_char(ch);
                    }
                }
            }
            'm' => self.apply_sgr(params),
            's' => self.screen.grid_mut().save_cursor(),
            'u' => self.screen.grid_mut().restore_cursor(),
            'n' => {
                if params.first().copied().unwrap_or(0) == 6 {
                    let (row, col) = self.screen.cursor_position();
                    self.responses
                        .push(format!("\x1b[{};{}R", row + 1, col + 1).into_bytes());
                }
            }
            'c' | 't' | 'q' | 'h' | 'l' => {}
            _ => {}
        }
    }

    fn set_private_mode(&mut self, mode: u32, enable: bool) {
        match mode {
            1 => self.screen.application_cursor = enable,
            1007 => self.screen.alternate_scroll = enable,
            25 => self.screen.cursor_visible = enable,
            7 => self.screen.auto_wrap = enable,
            47 | 1047 | 1049 => {
                if enable && !self.screen.alt_active {
                    self.screen.main.save_cursor();
                    self.screen.alt_active = true;
                    self.screen.alt.clear_all();
                    self.screen.alt.scroll_top = 0;
                    self.screen.alt.scroll_bottom = self.screen.alt.rows.saturating_sub(1);
                    self.screen.alt.row = 0;
                    self.screen.alt.col = 0;
                } else if !enable && self.screen.alt_active {
                    self.screen.alt_active = false;
                    if mode == 1049 {
                        self.screen.main.restore_cursor();
                    }
                    self.screen.scrollback_offset = 0;
                }
            }
            1048 => {
                if enable {
                    self.screen.grid_mut().save_cursor();
                } else {
                    self.screen.grid_mut().restore_cursor();
                }
            }
            1000 => {
                self.screen.mouse_mode = if enable {
                    MouseProtocolMode::Press
                } else {
                    MouseProtocolMode::None
                }
            }
            1001 => {
                self.screen.mouse_mode = if enable {
                    MouseProtocolMode::PressRelease
                } else {
                    MouseProtocolMode::None
                }
            }
            1002 => {
                self.screen.mouse_mode = if enable {
                    MouseProtocolMode::ButtonMotion
                } else {
                    MouseProtocolMode::None
                }
            }
            1003 => {
                self.screen.mouse_mode = if enable {
                    MouseProtocolMode::AnyMotion
                } else {
                    MouseProtocolMode::None
                }
            }
            1006 => {
                self.screen.mouse_encoding = if enable {
                    MouseProtocolEncoding::Sgr
                } else {
                    MouseProtocolEncoding::Default
                };
            }
            1005 => {
                self.screen.mouse_encoding = if enable {
                    MouseProtocolEncoding::Utf8
                } else {
                    MouseProtocolEncoding::Default
                };
            }
            2004 => self.screen.bracketed_paste = enable,
            _ => {}
        }
    }

    fn apply_sgr(&mut self, params: &[u32]) {
        let grid = self.screen.grid_mut();
        if params.is_empty() || params == [0] {
            grid.attrs = Attrs::default();
            return;
        }
        let mut index = 0;
        while index < params.len() {
            let code = params[index];
            match code {
                0 => grid.attrs = Attrs::default(),
                1 => grid.attrs.bold = true,
                2 => grid.attrs.dim = true,
                3 => grid.attrs.italic = true,
                4 => grid.attrs.underline = true,
                7 => grid.attrs.inverse = true,
                22 => {
                    grid.attrs.bold = false;
                    grid.attrs.dim = false;
                }
                23 => grid.attrs.italic = false,
                24 => grid.attrs.underline = false,
                27 => grid.attrs.inverse = false,
                30..=37 => grid.attrs.fg = Color::Idx((code - 30) as u8),
                39 => grid.attrs.fg = Color::Default,
                40..=47 => grid.attrs.bg = Color::Idx((code - 40) as u8),
                49 => grid.attrs.bg = Color::Default,
                90..=97 => grid.attrs.fg = Color::Idx((code - 90 + 8) as u8),
                100..=107 => grid.attrs.bg = Color::Idx((code - 100 + 8) as u8),
                38 | 48 => {
                    let target_fg = code == 38;
                    if let Some(&mode) = params.get(index + 1) {
                        if mode == 5 {
                            if let Some(&value) = params.get(index + 2) {
                                let color = Color::Idx(value.min(255) as u8);
                                if target_fg {
                                    grid.attrs.fg = color;
                                } else {
                                    grid.attrs.bg = color;
                                }
                            }
                            index += 2;
                        } else if mode == 2 {
                            if let (Some(&r), Some(&g), Some(&b)) = (
                                params.get(index + 2),
                                params.get(index + 3),
                                params.get(index + 4),
                            ) {
                                let color = Color::Rgb(
                                    r.min(255) as u8,
                                    g.min(255) as u8,
                                    b.min(255) as u8,
                                );
                                if target_fg {
                                    grid.attrs.fg = color;
                                } else {
                                    grid.attrs.bg = color;
                                }
                            }
                            index += 4;
                        }
                    }
                }
                _ => {}
            }
            index += 1;
        }
    }

    fn reset_terminal(&mut self) {
        self.screen.main.hard_reset();
        self.screen.alt.hard_reset();
        self.screen.alt_active = false;
        self.screen.scrollback_offset = 0;
        self.screen.cursor_visible = true;
        self.screen.application_cursor = false;
        self.screen.alternate_scroll = true;
        self.screen.bracketed_paste = false;
        self.screen.mouse_mode = MouseProtocolMode::None;
        self.screen.mouse_encoding = MouseProtocolEncoding::Default;
        self.screen.auto_wrap = true;
        self.state = State::Ground;
        self.params.clear();
        self.private = 0;
        self.intermediates.clear();
        self.pending_utf8.clear();
        self.param_started = false;
        self.last_printed = None;
        self.responses.clear();
    }

    fn escape(&mut self, byte: u8) {
        match byte {
            b'[' => {
                self.state = State::Csi;
                self.params.clear();
                self.private = 0;
                self.intermediates.clear();
            }
            b']' => self.state = State::Osc,
            b'P' | b'^' | b'_' => self.state = State::String,
            b'(' | b')' | b'*' | b'+' | b'#' => {
                self.state = State::EscapeIntermediate;
                self.intermediates.clear();
            }
            b'7' => {
                self.screen.grid_mut().save_cursor();
                self.state = State::Ground;
            }
            b'8' => {
                self.screen.grid_mut().restore_cursor();
                self.state = State::Ground;
            }
            b'M' => {
                self.screen.grid_mut().reverse_index();
                self.state = State::Ground;
            }
            b'D' => {
                self.screen.grid_mut().linefeed();
                self.state = State::Ground;
            }
            b'E' => {
                let grid = self.screen.grid_mut();
                grid.col = 0;
                grid.linefeed();
                self.state = State::Ground;
            }
            b'c' => {
                self.reset_terminal();
            }
            _ => self.state = State::Ground,
        }
    }
}

fn row_text_of(row: &Row, from: u16, to: u16) -> String {
    let max = row.cells.len().saturating_sub(1) as u16;
    let to = to.min(max);
    let mut out = String::new();
    for col in from..=to {
        if let Some(cell) = row.cells.get(col as usize) {
            if cell.continuation {
                continue;
            }
            if cell.has_contents() {
                out.push_str(cell.contents());
            } else {
                out.push(' ');
            }
        }
    }
    out
}

fn row_text_padding_of(row: &Row, from: u16, to: u16) -> String {
    let max = row.cells.len().saturating_sub(1) as u16;
    let to = to.min(max);
    let mut out = String::new();
    let mut pending_padding = 0usize;
    for col in from..=to {
        let Some(cell) = row.cells.get(col as usize) else {
            continue;
        };
        if cell.continuation {
            continue;
        }
        if cell.has_contents() {
            if pending_padding > 0 {
                out.push_str(&" ".repeat(pending_padding));
                pending_padding = 0;
            }
            out.push_str(cell.contents());
        } else if cell.is_padding() {
            pending_padding += 1;
        } else {
            if pending_padding > 0 {
                out.push_str(&" ".repeat(pending_padding));
                pending_padding = 0;
            }
            out.push(' ');
        }
    }
    out
}

fn char_width(ch: char) -> usize {
    let code = ch as u32;
    if code < 0x80 {
        usize::from(code != 0)
    } else if is_zero_width(code) {
        0
    } else if (0x1100..=0x115f).contains(&code)
        || (0x2e80..=0xa4cf).contains(&code)
        || (0xac00..=0xd7a3).contains(&code)
        || (0xf900..=0xfaff).contains(&code)
        || (0xfe30..=0xfe4f).contains(&code)
        || (0xff00..=0xff60).contains(&code)
        || (0xffe0..=0xffe6).contains(&code)
        || (0x1f300..=0x1faff).contains(&code)
        || (0x20000..=0x3fffd).contains(&code)
    {
        2
    } else {
        1
    }
}

fn is_zero_width(code: u32) -> bool {
    if code < 0x300 {
        return code == 0;
    }
    code == 0x200d
        || code == 0x20e3
        || (0x0300..=0x036f).contains(&code)
        || (0x1ab0..=0x1aff).contains(&code)
        || (0x1dc0..=0x1dff).contains(&code)
        || (0x20d0..=0x20ff).contains(&code)
        || (0xfe00..=0xfe0f).contains(&code)
        || (0xfe20..=0xfe2f).contains(&code)
        || (0xe0100..=0xe01ef).contains(&code)
        || (0x1f3fb..=0x1f3ff).contains(&code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_runs_match_bytewise_vt_parsing() {
        let mut fast = parser(4, 9, 20);
        let mut scalar = parser(4, 9, 20);
        let input = "12345678界\x1b[1;2H界\x1b[1;3Habc\r\nAé 👩\u{200d}Z\x1b[3b\r\n\x1b[?7l123456789AB\x1b[?7h\x1b[?1049h\x1b[31malt\x1b[?1049l\x1b[6n";
        for chunk in input.as_bytes().chunks(11) {
            fast.process(chunk);
            for &byte in chunk {
                scalar.feed(byte);
            }
            scalar.screen.sync_scrollback();
            assert_eq!(fast.screen.contents(), scalar.screen.contents());
            assert_eq!(
                fast.screen.readable_history_text(),
                scalar.screen.readable_history_text()
            );
            for row in 0..4 {
                for col in 0..9 {
                    assert_eq!(
                        format!("{:?}", fast.screen.cell(row, col)),
                        format!("{:?}", scalar.screen.cell(row, col))
                    );
                }
            }
            assert_eq!(
                fast.screen.cursor_position(),
                scalar.screen.cursor_position()
            );
            assert_eq!(fast.last_printed, scalar.last_printed);
            assert_eq!(fast.take_responses(), scalar.take_responses());
        }
    }

    fn parser(rows: u16, cols: u16, scrollback: usize) -> Parser {
        Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            scrollback,
        )
    }

    #[test]
    fn parses_text_newlines_and_wrap() {
        let mut p = parser(4, 5, 10);
        p.process(b"abcdefg\r\nhi");
        assert_eq!(p.screen().cursor_position(), (2, 2));
        assert!(p.screen().row_wrapped(0));
        assert_eq!(p.screen().cell(0, 0).unwrap().contents(), "a");
        assert_eq!(p.screen().cell(1, 0).unwrap().contents(), "f");
        assert_eq!(p.screen().cell(1, 1).unwrap().contents(), "g");
        assert_eq!(p.screen().cell(2, 0).unwrap().contents(), "h");
        assert_eq!(p.screen().cell(2, 1).unwrap().contents(), "i");
    }

    #[test]
    fn handles_colors_cursor_and_clear() {
        let mut p = parser(4, 10, 10);
        p.process(b"\x1b[31;1mred\x1b[0m");
        let cell = p.screen().cell(0, 0).unwrap();
        assert_eq!(cell.fgcolor(), Color::Idx(1));
        assert!(cell.bold());
        p.process(b"\x1b[2;3Hhere");
        assert_eq!(p.screen().cell(1, 2).unwrap().contents(), "h");
        p.process(b"\x1b[2J");
        assert!(!p.screen().cell(1, 2).unwrap().has_contents());
    }

    #[test]
    fn handles_scrollback_and_alternate_screen() {
        let mut p = parser(2, 4, 10);
        p.process(b"one\r\ntwo\r\nthree");
        assert!(p.screen().scrollback_len() >= 1);
        p.screen_mut().set_scrollback(1);
        assert_eq!(p.screen().cell(0, 0).unwrap().contents(), "t");
        p.process(b"\x1b[?1049hALT");
        assert!(p.screen().alternate_screen());
        assert_eq!(p.screen().cell(0, 0).unwrap().contents(), "A");
        p.process(b"\x1b[?1049l");
        assert!(!p.screen().alternate_screen());
        assert_eq!(p.screen().cell(0, 0).unwrap().contents(), "t");
    }

    #[test]
    fn decodes_utf8_wide_and_modes() {
        let mut p = parser(3, 10, 10);
        let bytes = "中a".as_bytes();
        p.process(&bytes[..2]);
        p.process(&bytes[2..]);
        assert_eq!(p.screen().cell(0, 0).unwrap().contents(), "中");
        assert!(p.screen().cell(0, 0).unwrap().is_wide());
        assert!(p.screen().cell(0, 1).unwrap().is_wide_continuation());
        assert_eq!(p.screen().cell(0, 2).unwrap().contents(), "a");
        p.process(b"\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[?1h");
        assert_eq!(p.screen().mouse_protocol_mode(), MouseProtocolMode::Press);
        assert_eq!(
            p.screen().mouse_protocol_encoding(),
            MouseProtocolEncoding::Sgr
        );
        assert!(p.screen().bracketed_paste());
        assert!(p.screen().application_cursor());
    }

    #[test]
    fn copies_wrapped_selection_without_break() {
        let mut p = parser(3, 5, 10);
        p.process(b"hello world");
        let text = p.screen().contents_between(0, 0, 2, 0);
        assert_eq!(text, "hello world");
    }
    #[test]
    fn audit_wrap() {
        let mut p = parser(2, 3, 5);
        p.process(b"\x1b[?7labcd");
        assert_eq!(p.screen().contents(), "abd");
    }
    #[test]
    fn audit_accent() {
        let mut p = parser(2, 5, 5);
        p.process("e\u{301}".as_bytes());
        assert_eq!(p.screen().contents(), "e\u{301}");
    }
    #[test]
    fn audit_wide() {
        let mut p = parser(2, 5, 5);
        p.process("中a\rX".as_bytes());
        assert_eq!(p.screen().contents(), "X a");
    }
    #[test]
    fn audit_resize() {
        let mut p = parser(3, 10, 5);
        p.process(b"top\r\nmid\r\nprompt");
        p.set_size(NonZeroU16::new(2).unwrap(), NonZeroU16::new(10).unwrap());
        assert!(p.screen().contents().contains("prompt"));
    }
    #[test]
    fn audit_scrolled_metrics() {
        let mut p = parser(2, 60, 5);
        p.process(b"context: 3% (3/100)\r\nold\r\ncontext: 9% (9/100)");
        let read = |p: &Parser| {
            crate::screen_metrics::parse_context_line(&p.screen().contents_live())
                .unwrap()
                .used
        };
        assert_eq!(read(&p), 9);
        p.screen_mut().set_scrollback(1);
        assert_eq!(read(&p), 9);
    }
    #[test]
    fn audit_scroll_anchor() {
        let mut p = parser(2, 5, 10);
        p.process(b"one\r\ntwo\r\nthree");
        p.screen_mut().set_scrollback(1);
        let before = p.screen().contents();
        p.process(b"\r\nfour");
        assert_eq!(p.screen().contents(), before);
    }

    #[test]
    fn deeper_resize_top() {
        let mut p = parser(5, 12, 8);
        p.process(b"prompt> ");
        p.set_size(NonZeroU16::new(3).unwrap(), NonZeroU16::new(12).unwrap());
        assert!(p.screen().contents_live().contains("prompt>"));
    }
    #[test]
    fn deeper_resize_width() {
        let mut p = parser(4, 12, 8);
        p.process(b"abcdefghijkl");
        for w in [6, 12] {
            p.set_size(NonZeroU16::new(4).unwrap(), NonZeroU16::new(w).unwrap());
        }
        assert_eq!(p.screen().contents_live().replace('\n', ""), "abcdefghijkl");
    }
    #[test]
    fn deeper_ed3() {
        let mut p = parser(2, 10, 8);
        p.process(b"one\r\ntwo\r\nthree");
        let before = p.screen().contents_live();
        p.process(b"\x1b[3J");
        assert_eq!(p.screen().scrollback_len(), 0);
        assert_eq!(p.screen().contents_live(), before);
    }
    #[test]
    fn deeper_ris() {
        let mut p = parser(3, 16, 8);
        p.process(b"\x1b[?1h\x1b[?2004h\x1b[?1003h\x1bc");
        assert_eq!(
            (
                p.screen().application_cursor(),
                p.screen().bracketed_paste(),
                p.screen().mouse_protocol_mode()
            ),
            (false, false, MouseProtocolMode::None)
        );
    }
    #[test]
    fn deeper_rep() {
        let mut p = parser(4, 10, 8);
        p.process(b"x\x1b[3b");
        assert_eq!(p.screen().contents(), "xxxx");
    }
    #[test]
    fn deeper_hpr() {
        let mut p = parser(6, 10, 8);
        p.process(b"\x1b[3;2H\x1b[2a");
        assert_eq!(p.screen().cursor_position(), (2, 3));
    }
    #[test]
    fn deeper_vpr() {
        let mut p = parser(6, 10, 8);
        p.process(b"\x1b[3;2H\x1b[2e");
        assert_eq!(p.screen().cursor_position(), (4, 1));
    }
    #[test]
    fn deeper_empty_param() {
        let mut p = parser(6, 10, 8);
        p.process(b"\x1b[;4H");
        assert_eq!(p.screen().cursor_position(), (0, 3));
    }
    #[test]
    fn deeper_margin_origin() {
        let mut p = parser(6, 10, 8);
        p.process(b"\x1b[2;5r");
        assert_eq!(p.screen().cursor_position(), (0, 0));
    }
    #[test]
    fn deeper_erase_wide() {
        let mut p = parser(3, 12, 8);
        p.process("中A\r\x1b[X".as_bytes());
        assert_eq!(p.screen().contents(), "  A");
    }
    #[test]
    fn deeper_wrap_copy() {
        let mut p = parser(3, 4, 8);
        p.process(b"abcde\x1b[H\x1b[2KX\r\nY");
        assert_eq!(p.screen().contents_between(0, 0, 1, 3), "X\nY");
    }
    #[test]
    fn deeper_zwj() {
        let mut p = parser(3, 20, 8);
        p.process("👩‍💻X".as_bytes());
        assert_eq!(p.screen().cursor_position(), (0, 3));
    }
    #[test]
    fn deeper_skin() {
        let mut p = parser(3, 20, 8);
        p.process("👍🏽X".as_bytes());
        assert_eq!(p.screen().cursor_position(), (0, 3));
    }
    #[test]
    fn deeper_wide_accent() {
        let mut p = parser(3, 20, 8);
        p.process("中\u{301}X".as_bytes());
        assert_eq!(p.screen().contents(), "中\u{301}X");
    }
    #[test]
    fn deeper_resize_anchor() {
        let mut p = parser(2, 12, 8);
        p.process(b"one\r\ntwo\r\nthree");
        p.screen_mut().set_scrollback(1);
        p.set_size(NonZeroU16::new(2).unwrap(), NonZeroU16::new(14).unwrap());
        assert!(p.screen().contents().starts_with("one"));
    }

    #[test]
    fn deeper_charset() {
        let mut p = parser(3, 20, 10);
        p.process(b"ok\x1b(B!");
        assert_eq!(p.screen().contents(), "ok!");
    }
    #[test]
    fn deeper_copy_space() {
        let mut p = parser(3, 4, 10);
        p.process(b"foo bar");
        assert_eq!(p.screen().contents_between(0, 0, 1, 3), "foo bar");
    }
    #[test]
    fn deeper_control_split() {
        let mut p = parser(3, 20, 10);
        for b in "\x1b[38;2;1;2;3m中文\x1b[0m".as_bytes() {
            p.process(&[*b]);
        }
        assert_eq!(p.screen().contents(), "中文");
        assert_eq!(
            p.screen().cell(0, 0).unwrap().fgcolor(),
            Color::Rgb(1, 2, 3)
        );
    }
    #[test]
    fn deeper_control_alt() {
        let mut p = parser(3, 20, 10);
        p.process(b"main\x1b[?1049halt\x1b[?1049l");
        assert_eq!(p.screen().contents(), "main");
    }

    #[test]
    fn history_replay_drops_terminal_modes_and_partial_sequences() {
        let mut p = parser(3, 20, 10);
        p.replay_history(b"\x1b[?1049h\x1b[?2004h\x1b[?1003h\x1b]0;unfinished");
        p.process(b"NEW_PROMPT>");
        assert!(!p.screen().alternate_screen());
        assert!(!p.screen().bracketed_paste());
        assert_eq!(p.screen().mouse_protocol_mode(), MouseProtocolMode::None);
        assert_eq!(p.screen().contents_live(), "NEW_PROMPT>");
    }

    #[test]
    fn history_replay_keeps_readable_text_only_for_new_terminal() {
        let mut p = parser(3, 20, 10);
        p.replay_history(b"\x1b[?1049h\x1b[31mhello\x1b[0m\x1b[?1049l\r\nworld\r\n");
        p.process(b"NEW");
        let text = p.screen().contents_live();
        assert!(!text.contains("hello"));
        assert!(text.contains("world"));
        assert!(text.contains("NEW"));
        assert_eq!(p.screen().cell(0, 0).unwrap().fgcolor(), Color::Default);
    }

    #[test]
    fn dsr_reports_cursor_at_query_time() {
        let mut p = parser(5, 10, 10);
        p.process(b"ab\x1b[6n\x1b[3;4H");
        assert_eq!(p.take_responses(), vec![b"\x1b[1;3R".to_vec()]);
    }

    fn review_size(p: &mut Parser, h: u16, w: u16) {
        p.set_size(NonZeroU16::new(h).unwrap(), NonZeroU16::new(w).unwrap());
    }
    #[test]
    fn revisit_margin_append() {
        let mut p = parser(4, 4, 100);
        p.process(b"abcd");
        review_size(&mut p, 4, 8);
        p.process(b"E");
        assert_eq!(p.screen().contents(), "abcdE");
    }
    #[test]
    fn revisit_empty_line_cursor() {
        let mut p = parser(3, 10, 30);
        p.process(b"\x1b[2;5H");
        review_size(&mut p, 3, 15);
        assert_eq!(p.screen().cursor_position(), (1, 4));
    }
    #[test]
    fn revisit_wide_split() {
        let mut p = parser(4, 10, 30);
        p.process("abc中x".as_bytes());
        review_size(&mut p, 4, 4);
        assert!(
            !p.screen().cell(0, 3).unwrap().is_wide()
                && !p.screen().cell(1, 0).unwrap().is_wide_continuation()
        );
    }
    #[test]
    fn revisit_bottom_content() {
        let mut p = parser(4, 10, 30);
        p.process(b"one\r\ntwo\r\nthree\r\nfour\x1b[H");
        review_size(&mut p, 2, 10);
        review_size(&mut p, 4, 10);
        assert!(p.screen().readable_history_text().contains("four"));
    }
    #[test]
    fn revisit_replay_modes() {
        let mut p = parser(4, 20, 30);
        p.replay_history(b"\x1b[?1049h\x1b[?2004h\x1b[?1003h");
        p.process(b"PROMPT");
        assert!(
            !p.screen().bracketed_paste()
                && !p.screen().alternate_screen()
                && p.screen().contents_live().contains("PROMPT")
        );
    }

    #[test]
    fn check126_shrink_exact_width() {
        let mut p = parser(3, 8, 30);
        p.process(b"abcd");
        review_size(&mut p, 3, 4);
        p.process(b"e");
        assert_eq!(p.screen().readable_history_text().trim_end(), "abcde");
    }
    #[test]
    fn check126_height_pending() {
        let mut p = parser(3, 4, 30);
        p.process(b"abcd");
        review_size(&mut p, 4, 4);
        p.process(b"e");
        assert_eq!(p.screen().readable_history_text().trim_end(), "abcde");
    }
    #[test]
    fn check126_cursor_after_gap() {
        let mut p = parser(3, 10, 30);
        p.process(b"head\r\nX\x1b[2;7H");
        assert_eq!(p.screen().cursor_position(), (1, 6));
        review_size(&mut p, 3, 12);
        p.process(b"Z");
        assert_eq!(p.screen().contents_live(), "head\nX     Z");
    }
    #[test]
    fn check126_gap_line() {
        let mut p = parser(3, 10, 30);
        p.process(b"head\r\n\r\ntail\x1b[2;1H");
        review_size(&mut p, 2, 10);
        p.process(b"X");
        assert!(
            p.screen().readable_history_text().contains("tail"),
            "history {:?}",
            p.screen().readable_history_text()
        );
    }
    #[test]
    fn check126_view_anchor() {
        let mut p = parser(2, 10, 30);
        p.process(b"aaaaaaaa\r\nbbbbbbbb\r\ncccccccc\r\ndddddddd");
        p.screen_mut().set_scrollback(2);
        assert!(p.screen().contents().starts_with("aaaa"));
        review_size(&mut p, 2, 5);
        assert!(
            p.screen().contents().starts_with("aaaa"),
            "viewport {:?}",
            p.screen().contents()
        );
    }
    #[test]
    fn check126_control_widen() {
        let mut p = parser(3, 4, 30);
        p.process(b"abcd");
        review_size(&mut p, 3, 8);
        p.process(b"e");
        assert_eq!(p.screen().contents_live(), "abcde");
    }

    #[test]
    fn check127_shrink_visible() {
        let mut p = parser(5, 8, 20);
        p.process(b"abcdefgh");
        review_size(&mut p, 5, 4);
        assert_eq!(p.screen().contents_live(), "abcd\nefgh");
    }
    #[test]
    fn check127_alt_shrink() {
        let mut p = parser(5, 8, 20);
        p.process(b"\x1b[?1049habcdefgh");
        assert!(p.screen().alternate_screen());
        review_size(&mut p, 5, 4);
        assert_eq!(p.screen().contents_live(), "abcd\nefgh");
    }
    #[test]
    fn check127_cursor_shrink() {
        let mut p = parser(3, 10, 30);
        p.process(b"head\r\nnext\r\ntail\x1b[1;1H");
        review_size(&mut p, 2, 10);
        p.process(b"X");
        assert!(
            p.screen().readable_history_text().contains("next"),
            "history {:?}",
            p.screen().readable_history_text()
        );
    }
    #[test]
    fn check127_height_anchor() {
        let mut p = parser(3, 8, 30);
        p.process(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        p.screen_mut().set_scrollback(2);
        assert!(p.screen().contents().starts_with("one"));
        review_size(&mut p, 2, 8);
        assert!(
            p.screen().contents().starts_with("one"),
            "view {:?}",
            p.screen().contents()
        );
    }
    #[test]
    fn check127_history_replay() {
        let mut p = parser(5, 4, 20);
        p.replay_history("abc中Z".as_bytes());
        review_size(&mut p, 5, 12);
        assert_eq!(p.screen().readable_history_text().trim_end(), "abc中Z");
    }
    #[test]
    fn check127_delete_wide() {
        let mut p = parser(2, 8, 20);
        p.process("中A\r\x1b[P".as_bytes());
        assert!(
            !p.screen().cell(0, 0).unwrap().is_wide_continuation(),
            "orphan continuation in column 0"
        );
    }
    #[test]
    fn check127_insert_wide() {
        let mut p = parser(2, 4, 20);
        p.process("AB中\r\x1b[@".as_bytes());
        assert!(
            !p.screen().cell(0, 3).unwrap().is_wide(),
            "orphan wide lead in last column"
        );
    }
    #[test]
    fn check127_gap_inside_wrap() {
        let mut p = parser(4, 4, 20);
        p.process(b"X\x1b[2;4HY");
        review_size(&mut p, 4, 2);
        review_size(&mut p, 4, 8);
        assert_eq!(p.screen().readable_history_text().trim_end(), "X\r\n   Y");
    }
    #[test]
    fn check127_combined_resize() {
        let mut p = parser(2, 8, 20);
        p.process(b"abcdefgh\r\nABCDEFGH");
        review_size(&mut p, 4, 4);
        assert_eq!(p.screen().contents_live(), "abcd\nefgh\nABCD\nEFGH");
    }
    #[test]
    fn check127_reflow_capacity() {
        let mut p = parser(20, 100, 1000);
        p.process(&vec![b'x'; 20_000]);
        review_size(&mut p, 20, 99);
        let g = &p.screen().main;
        let rows = g.scrollback.len() + g.cells.len();
        let cap: usize = g
            .scrollback
            .iter()
            .chain(g.cells.iter())
            .map(|r| r.cells.capacity())
            .sum();
        assert!(
            cap <= rows * 100 * 4,
            "capacity {cap} for {rows} rows, Cell bytes {}",
            std::mem::size_of::<Cell>()
        );
    }
}
