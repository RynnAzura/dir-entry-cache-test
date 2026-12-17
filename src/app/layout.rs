use crate::TimelineYearJump;
use crate::db::TimelineBucket;
use slint::SharedString;

use super::TILE_GAP;
use super::helpers::format_month_label;

/// Relación de aspecto base (4:3) para tarjetas de carpeta en modo justificado,
/// consistente con la proporción visual de las tarjetas en modo uniforme (`exact_h = exact_w * 0.74`).
pub(super) const FOLDER_ASPECT_X1000: u16 = 1333;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ScrollAnchor {
    None,
    Folder(usize),
    Media { index: usize, rowid: Option<i64> },
}

pub(super) enum RowPlan {
    Header {
        title: String,
        count: String,
    },
    /// Fila de tarjetas que puede contener solo carpetas (`media_count == 0`),
    /// solo archivos multimedia (`folder_count == 0`) o una fila mixta de transición
    /// donde las carpetas ocupan las primeras `folder_count` columnas y los archivos
    /// multimedia continúan inmediatamente en las columnas siguientes.
    TileRow {
        folder_start: usize,
        folder_count: usize,
        media_start: usize,
        media_count: usize,
        row_h: f32,
    },
}

pub(super) struct GridLayoutEngine {
    pub(super) cols: usize,
    pub(super) justified: bool,
    pub(super) target_row_h: f32,
    pub(super) target_col_w: f32,
    pub(super) usable_w: f32,
    pub(super) card_w: f32,
    pub(super) card_h: f32,
    pub(super) effective_card_w: f32,
    pub(super) rows: Vec<RowPlan>,
    /// Índice ordenado `(media_start, row_idx)` para búsqueda binaria O(log R)
    media_row_index: Vec<(usize, usize)>,
    /// Offset Y acumulado por fila (`len == rows.len() + 1`) para búsqueda binaria O(log R)
    row_offsets: Vec<f32>,
    /// Anchos justificados por índice de carpeta (`0..folder_count`)
    pub(super) folder_tile_widths: Vec<f32>,
    /// Anchos justificados por índice multimedia (`0..total_files`)
    pub(super) tile_widths: Vec<f32>,
    /// `(year_label, y_offset, row_idx)` para saltos exactos por índice de fila en `ListView`
    year_jumps: Vec<(String, f32, usize)>,
    pub(super) active_year_idx: Option<usize>,
}

impl GridLayoutEngine {
    pub(super) fn new(justified: bool, target_row_h: f32) -> Self {
        Self {
            cols: 5,
            justified,
            target_row_h,
            target_col_w: 214.0,
            usable_w: 990.0,
            card_w: 204.0,
            card_h: 152.0,
            effective_card_w: 204.0,
            rows: Vec::new(),
            media_row_index: Vec::new(),
            row_offsets: vec![0.0],
            folder_tile_widths: Vec::new(),
            tile_widths: Vec::new(),
            year_jumps: Vec::new(),
            active_year_idx: None,
        }
    }

    pub(super) fn total_height(&self) -> f32 {
        self.row_offsets.last().copied().unwrap_or(0.0)
    }

    pub(super) fn find_media_row(&self, media_idx: usize) -> Option<usize> {
        let pos = self
            .media_row_index
            .partition_point(|&(start, _)| start <= media_idx);
        let &(_, row_idx) = self.media_row_index.get(pos.checked_sub(1)?)?;
        match self.rows.get(row_idx) {
            Some(RowPlan::TileRow {
                media_start,
                media_count,
                ..
            }) if *media_count > 0
                && media_idx >= *media_start
                && media_idx < *media_start + *media_count =>
            {
                Some(row_idx)
            }
            _ => None,
        }
    }

    pub(super) fn find_media_rows_in_range(&self, start_idx: usize, end_excl: usize) -> Vec<usize> {
        if start_idx >= end_excl || self.media_row_index.is_empty() {
            return Vec::new();
        }
        let first = self
            .media_row_index
            .partition_point(|&(m_start, _)| m_start <= start_idx)
            .saturating_sub(1);
        let mut out = Vec::new();
        for &(_, row_idx) in &self.media_row_index[first..] {
            if let RowPlan::TileRow {
                media_start,
                media_count,
                ..
            } = self.rows[row_idx]
            {
                if media_count == 0 {
                    continue;
                }
                if media_start >= end_excl {
                    break;
                }
                if media_start + media_count > start_idx {
                    out.push(row_idx);
                }
            }
        }
        out
    }

    pub(super) fn visible_row_range(&self, scroll_y: f32, viewport_h: f32) -> (usize, usize) {
        let len = self.rows.len();
        if len == 0 {
            return (0, 0);
        }
        let top = (-scroll_y).max(0.0);
        let bottom = top + viewport_h.max(400.0);
        let first = self.row_offsets[1..]
            .partition_point(|&end_y| end_y < top)
            .min(len - 1);
        let last_excl = self.row_offsets[..len].partition_point(|&start_y| start_y <= bottom);
        let last = last_excl.saturating_sub(1).max(first).min(len - 1);
        (first.saturating_sub(1), (last + 1).min(len - 1))
    }

    /// Dado una fila superior `top_row`, calcula la última fila que cabe en `viewport_h`
    /// usando alturas locales exactas (inmune al desfase de `content-height` de `ListView`).
    pub(super) fn row_span_down_from(&self, top_row: usize, viewport_h: f32) -> usize {
        let len = self.rows.len();
        if len == 0 {
            return 0;
        }
        let top = top_row.min(len - 1);
        let start_y = self.row_offsets[top];
        let bottom_y = start_y + viewport_h.max(400.0);
        let last_excl = self.row_offsets[..len].partition_point(|&y| y <= bottom_y);
        last_excl.saturating_sub(1).max(top).min(len - 1)
    }

    /// Dado una fila inferior `bot_row`, calcula la primera fila que cabe en `viewport_h`
    /// hacia arriba desde el borde inferior de `bot_row`.
    pub(super) fn row_span_up_from(&self, bot_row: usize, viewport_h: f32) -> usize {
        let len = self.rows.len();
        if len == 0 {
            return 0;
        }
        let bot = bot_row.min(len - 1);
        let end_y = self.row_offsets[bot + 1];
        let top_y = (end_y - viewport_h.max(400.0)).max(0.0);
        self.row_offsets[1..=bot + 1]
            .partition_point(|&row_end| row_end < top_y)
            .min(bot)
    }

    pub(super) fn visible_media_rows_in_range(&self, first: usize, last: usize) -> Vec<usize> {
        if self.rows.is_empty() {
            return Vec::new();
        }
        let max_row = self.rows.len() - 1;
        let start = first.min(max_row).saturating_sub(12);
        let end = last.min(max_row).saturating_add(12).min(max_row);
        (start..=end)
            .filter(|&r| {
                matches!(
                    self.rows[r],
                    RowPlan::TileRow { media_count, .. } if media_count > 0
                )
            })
            .collect()
    }

    pub(super) fn first_visible_media_row(&self, scroll_y: f32, viewport_h: f32) -> Option<usize> {
        let len = self.rows.len();
        if len == 0 {
            return None;
        }
        let top = (-scroll_y).max(0.0);
        let bottom = top + viewport_h.max(200.0);
        let first = self.row_offsets[1..]
            .partition_point(|&end_y| end_y <= top)
            .min(len - 1);
        let last_excl = self.row_offsets[..len].partition_point(|&start_y| start_y < bottom);
        let last = last_excl.saturating_sub(1).max(first).min(len - 1);
        (first..=last).find(|&r| {
            matches!(
                self.rows[r],
                RowPlan::TileRow { media_count, .. } if media_count > 0
            )
        })
    }

    pub(super) fn is_row_fully_visible(&self, row: usize, scroll_y: f32, viewport_h: f32) -> bool {
        if row >= self.rows.len() || row + 1 >= self.row_offsets.len() {
            return false;
        }
        let top = (-scroll_y).max(0.0);
        let bottom = top + viewport_h.max(200.0);
        let row_top = self.row_offsets[row];
        let row_bottom = self.row_offsets[row + 1];
        row_top >= top - 2.0 && row_bottom <= bottom + 2.0
    }

    pub(super) fn find_anchor_at_offset(&self, offset_y: f32) -> (ScrollAnchor, f32) {
        if offset_y <= 1.0 || self.rows.is_empty() {
            return (ScrollAnchor::None, 0.0);
        }
        let start_idx = self.row_offsets[1..]
            .partition_point(|&end_y| end_y <= offset_y)
            .min(self.rows.len() - 1);
        for idx in start_idx..self.rows.len() {
            let y = self.row_offsets[idx];
            let sub = (offset_y - y).max(0.0);
            match &self.rows[idx] {
                RowPlan::TileRow {
                    folder_start,
                    folder_count,
                    media_start,
                    media_count,
                    ..
                } => {
                    if *folder_count > 0 {
                        return (ScrollAnchor::Folder(*folder_start), sub);
                    }
                    if *media_count > 0 {
                        return (
                            ScrollAnchor::Media {
                                index: *media_start,
                                rowid: None,
                            },
                            sub,
                        );
                    }
                }
                RowPlan::Header { .. } => {}
            }
        }
        for idx in (0..start_idx).rev() {
            let y = self.row_offsets[idx];
            let sub = (offset_y - y).max(0.0);
            match &self.rows[idx] {
                RowPlan::TileRow {
                    folder_start,
                    folder_count,
                    media_start,
                    media_count,
                    ..
                } => {
                    if *folder_count > 0 {
                        return (ScrollAnchor::Folder(*folder_start), sub);
                    }
                    if *media_count > 0 {
                        return (
                            ScrollAnchor::Media {
                                index: *media_start,
                                rowid: None,
                            },
                            sub,
                        );
                    }
                }
                RowPlan::Header { .. } => {}
            }
        }
        (ScrollAnchor::None, 0.0)
    }

    pub(super) fn row_at_offset(&self, offset_y: f32) -> Option<usize> {
        if offset_y <= 1.0 || self.rows.is_empty() {
            return None;
        }
        let idx = self.row_offsets[1..].partition_point(|&end_y| end_y <= offset_y);
        Some(idx.min(self.rows.len() - 1))
    }

    pub(super) fn row_for_anchor(
        &self,
        anchor: &ScrollAnchor,
        total_files: usize,
    ) -> Option<usize> {
        match anchor {
            ScrollAnchor::None => None,
            ScrollAnchor::Folder(idx) => {
                let mut last_folder_row = None;
                for (r, plan) in self.rows.iter().enumerate() {
                    if let RowPlan::TileRow {
                        folder_start,
                        folder_count,
                        ..
                    } = plan
                        && *folder_count > 0
                    {
                        last_folder_row = Some(r);
                        if *idx >= *folder_start && *idx < *folder_start + *folder_count {
                            return Some(r);
                        }
                    }
                }
                last_folder_row
            }
            ScrollAnchor::Media { index, .. } => {
                if total_files == 0 {
                    return None;
                }
                let target_idx = (*index).min(total_files - 1);
                self.find_media_row(target_idx)
            }
        }
    }

    pub(super) fn offset_for_anchor(
        &self,
        anchor: &ScrollAnchor,
        sub_offset: f32,
        total_files: usize,
    ) -> f32 {
        match anchor {
            ScrollAnchor::None => 0.0,
            ScrollAnchor::Folder(idx) => {
                let mut last_folder_row = None;
                for (r, plan) in self.rows.iter().enumerate() {
                    if let RowPlan::TileRow {
                        folder_start,
                        folder_count,
                        ..
                    } = plan
                        && *folder_count > 0
                    {
                        last_folder_row = Some(r);
                        if *idx >= *folder_start && *idx < *folder_start + *folder_count {
                            let y = self.row_offsets[r];
                            let h = self.row_offsets[r + 1] - y;
                            return y + sub_offset.min(h);
                        }
                    }
                }
                if let Some(r) = last_folder_row {
                    self.row_offsets[r]
                } else {
                    0.0
                }
            }
            ScrollAnchor::Media { index, .. } => {
                if total_files == 0 {
                    return 0.0;
                }
                let target_idx = (*index).min(total_files - 1);
                if let Some(r) = self.find_media_row(target_idx) {
                    let y = self.row_offsets[r];
                    let h = self.row_offsets[r + 1] - y;
                    return y + sub_offset.min(h);
                }
                0.0
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_unified_range(
        &mut self,
        folder_start: usize,
        folder_end: usize,
        media_start: usize,
        media_end: usize,
        aspect_ratios: &[u16],
        usable_w: f32,
        uniform_cols: usize,
        uniform_row_h: f32,
        cur_y: &mut f32,
    ) {
        let f_len = folder_end.saturating_sub(folder_start);
        let m_len = media_end.saturating_sub(media_start);
        let total = f_len + m_len;
        if total == 0 {
            return;
        }

        let ratio_at = |stream_idx: usize| -> f32 {
            let raw = if stream_idx < f_len {
                FOLDER_ASPECT_X1000
            } else {
                let m_idx = media_start + (stream_idx - f_len);
                aspect_ratios.get(m_idx).copied().unwrap_or(1333)
            };
            (raw as f32) / 1000.0
        };

        if !self.justified {
            let cols = uniform_cols.max(1);
            let mut offset = 0usize;
            while offset < total {
                let take = (total - offset).min(cols);
                let f_lo = offset.min(f_len);
                let f_hi = (offset + take).min(f_len);
                let row_f_count = f_hi - f_lo;
                let row_f_start = folder_start + f_lo;
                let row_m_count = take - row_f_count;
                let row_m_start = media_start + offset.saturating_sub(f_len);

                let row_h = uniform_row_h;
                let row_idx = self.rows.len();
                if row_m_count > 0 {
                    self.media_row_index.push((row_m_start, row_idx));
                }
                self.rows.push(RowPlan::TileRow {
                    folder_start: row_f_start,
                    folder_count: row_f_count,
                    media_start: row_m_start,
                    media_count: row_m_count,
                    row_h,
                });
                *cur_y += row_h + 12.0;
                self.row_offsets.push(*cur_y);
                offset += take;
            }
            return;
        }

        let target_h = self.target_row_h.max(110.0);
        let mut i = 0usize;
        let mut widths: Vec<f32> = Vec::with_capacity(16);
        while i < total {
            let mut sum_ratios = 0.0f32;
            let mut count = 0usize;

            for j in i..total {
                let r = ratio_at(j);
                let next_sum = sum_ratios + r;
                let next_count = count + 1;
                let gaps = (next_count.saturating_sub(1) as f32) * TILE_GAP;
                let needed_w = next_sum * target_h + gaps;

                if count == 0 {
                    sum_ratios = next_sum;
                    count = 1;
                    if needed_w >= usable_w {
                        break;
                    }
                } else if needed_w >= usable_w {
                    let h_without =
                        (usable_w - (count.saturating_sub(1) as f32) * TILE_GAP) / sum_ratios;
                    let h_with = (usable_w - gaps) / next_sum;
                    if (h_with - target_h).abs() <= (h_without - target_h).abs()
                        && h_with >= target_h * 0.65
                    {
                        sum_ratios = next_sum;
                        count = next_count;
                    }
                    break;
                } else {
                    sum_ratios = next_sum;
                    count = next_count;
                }
            }

            let gaps = (count.saturating_sub(1) as f32) * TILE_GAP;
            let avail_imgs = (usable_w - gaps).max(1.0);
            let is_incomplete_tail =
                i + count == total && (sum_ratios * target_h + gaps) < usable_w * 0.86;

            let row_h = if is_incomplete_tail {
                target_h.round()
            } else {
                (avail_imgs / sum_ratios)
                    .clamp(target_h * 0.60, target_h * 1.45)
                    .round()
            };

            widths.clear();
            if is_incomplete_tail {
                let min_tail_w = (avail_imgs / count.max(1) as f32).min(56.0).max(1.0);
                for j in i..(i + count) {
                    let r = ratio_at(j);
                    widths.push((r * row_h).round().clamp(min_tail_w, avail_imgs));
                }
                let sum_w: f32 = widths.iter().sum();
                if sum_w > avail_imgs + 0.5 {
                    let scale = avail_imgs / sum_w.max(1.0);
                    for w in &mut widths {
                        *w = (*w * scale).floor().max(1.0);
                    }
                    let final_sum: f32 = widths.iter().sum();
                    if final_sum > avail_imgs
                        && let Some(last_w) = widths.last_mut()
                    {
                        *last_w = (*last_w - (final_sum - avail_imgs)).max(1.0);
                    }
                }
            } else {
                let mut used_w = 0.0f32;
                let min_tile_w = (avail_imgs / count.max(1) as f32).min(52.0);
                for k in 0..count {
                    let j = i + k;
                    let r = ratio_at(j);
                    let w = if k + 1 == count {
                        (avail_imgs - used_w).max(min_tile_w)
                    } else {
                        let raw = (avail_imgs * (r / sum_ratios)).floor().max(min_tile_w);
                        used_w += raw;
                        raw
                    };
                    widths.push(w);
                }
                let sum_w: f32 = widths.iter().sum();
                if sum_w > avail_imgs + 0.5 {
                    let mut excess = sum_w - avail_imgs;
                    let slack: f32 = widths.iter().map(|&w| (w - min_tile_w).max(0.0)).sum();
                    if slack > 0.5 {
                        for w in &mut widths {
                            let avail_shrink = (*w - min_tile_w).max(0.0);
                            if avail_shrink > 0.0 {
                                let cut = (excess * (avail_shrink / slack)).min(avail_shrink);
                                *w = (*w - cut).floor().max(min_tile_w);
                            }
                        }
                    } else {
                        let scale = avail_imgs / sum_w.max(1.0);
                        for w in &mut widths {
                            *w = (*w * scale).floor().max(1.0);
                        }
                    }
                    let final_sum: f32 = widths.iter().sum();
                    if final_sum > avail_imgs
                        && let Some(last_w) = widths.last_mut()
                    {
                        excess = final_sum - avail_imgs;
                        *last_w = (*last_w - excess).max(1.0);
                    }
                }
            }

            for (k, &w) in widths.iter().enumerate() {
                let j = i + k;
                if j < f_len {
                    let f_idx = folder_start + j;
                    if f_idx < self.folder_tile_widths.len() {
                        self.folder_tile_widths[f_idx] = w;
                    }
                } else {
                    let m_idx = media_start + (j - f_len);
                    if m_idx < self.tile_widths.len() {
                        self.tile_widths[m_idx] = w;
                    }
                }
            }

            let f_lo = i.min(f_len);
            let f_hi = (i + count).min(f_len);
            let row_f_count = f_hi - f_lo;
            let row_f_start = folder_start + f_lo;
            let row_m_count = count - row_f_count;
            let row_m_start = media_start + i.saturating_sub(f_len);

            let row_idx = self.rows.len();
            if row_m_count > 0 {
                self.media_row_index.push((row_m_start, row_idx));
            }
            self.rows.push(RowPlan::TileRow {
                folder_start: row_f_start,
                folder_count: row_f_count,
                media_start: row_m_start,
                media_count: row_m_count,
                row_h,
            });
            *cur_y += row_h + 12.0;
            self.row_offsets.push(*cur_y);
            i += count;
        }
    }

    pub(super) fn rebuild(
        &mut self,
        folder_count: usize,
        total_files: usize,
        aspect_ratios: &[u16],
        is_timeline: bool,
        timeline_buckets: &[TimelineBucket],
    ) {
        self.rows.clear();
        self.media_row_index.clear();
        self.row_offsets.clear();
        self.row_offsets.push(0.0);
        self.year_jumps.clear();
        self.active_year_idx = None;

        if self.justified {
            self.folder_tile_widths.resize(folder_count, self.card_w);
            self.tile_widths.resize(total_files, self.card_w);
        } else {
            self.folder_tile_widths.clear();
            self.tile_widths.clear();
        }

        let cols = self.cols.max(1);
        let has_multiple_years = if is_timeline {
            let mut first_year: Option<&str> = None;
            let mut multi = false;
            for b in timeline_buckets {
                if b.count > 0
                    && let Some(y) = b.key.split('-').next()
                {
                    match first_year {
                        None => first_year = Some(y),
                        Some(prev) if prev != y => {
                            multi = true;
                            break;
                        }
                        Some(_) => {}
                    }
                }
            }
            multi
        } else {
            false
        };
        let row_usable_w = (self.usable_w - if has_multiple_years { 58.0 } else { 0.0 }).max(200.0);
        let (uniform_cols, uniform_card_w, uniform_card_h) =
            if has_multiple_years && !self.justified {
                let target_w = self.target_col_w.max(120.0);
                let c = ((row_usable_w + TILE_GAP) / target_w).floor().max(1.0) as usize;
                let w = ((row_usable_w - (c.saturating_sub(1) as f32 * TILE_GAP)) / c as f32)
                    .clamp(110.0, 320.0);
                let h = (w * 0.74).round();
                (c, w, h)
            } else {
                (cols, self.card_w, self.card_h)
            };
        self.effective_card_w = uniform_card_w;

        let mut cur_y = 0.0f32;
        if is_timeline {
            if folder_count > 0 {
                self.push_unified_range(
                    0,
                    folder_count,
                    0,
                    0,
                    aspect_ratios,
                    row_usable_w,
                    uniform_cols,
                    uniform_card_h,
                    &mut cur_y,
                );
            }
            let mut offset = 0usize;
            for bucket in timeline_buckets {
                let count = bucket.count as usize;
                if count == 0 {
                    continue;
                }
                if let Some(yr) = bucket.key.split('-').next()
                    && !yr.is_empty()
                    && self.year_jumps.last().map(|(y, _, _)| y.as_str()) != Some(yr)
                {
                    let header_row = self.rows.len();
                    self.year_jumps.push((yr.to_string(), cur_y, header_row));
                }
                self.rows.push(RowPlan::Header {
                    title: format_month_label(&bucket.key),
                    count: count.to_string(),
                });
                cur_y += 44.0;
                self.row_offsets.push(cur_y);
                let next_offset = (offset + count).min(total_files);
                self.push_unified_range(
                    0,
                    0,
                    offset,
                    next_offset,
                    aspect_ratios,
                    row_usable_w,
                    uniform_cols,
                    uniform_card_h,
                    &mut cur_y,
                );
                offset = next_offset;
            }
        } else if folder_count > 0 || total_files > 0 {
            self.push_unified_range(
                0,
                folder_count,
                0,
                total_files,
                aspect_ratios,
                row_usable_w,
                uniform_cols,
                uniform_card_h,
                &mut cur_y,
            );
        }
    }

    pub(super) fn compute_active_year_idx(&self, scroll_y: f32) -> Option<usize> {
        if self.year_jumps.len() <= 1 {
            return None;
        }
        let pos = (-scroll_y).max(0.0) + 48.0;
        let idx = self
            .year_jumps
            .partition_point(|(_, y_off, _)| *y_off <= pos);
        Some(idx.saturating_sub(1))
    }

    pub(super) fn compute_active_year_for_row(&self, row_idx: usize) -> Option<usize> {
        if self.year_jumps.len() <= 1 {
            return None;
        }
        let idx = self.year_jumps.partition_point(|(_, _, r)| *r <= row_idx);
        Some(idx.saturating_sub(1))
    }

    pub(super) fn build_year_jump_items(&mut self, scroll_y: f32) -> Vec<TimelineYearJump> {
        let active = self.compute_active_year_idx(scroll_y);
        self.build_year_jump_items_with_active(active)
    }

    pub(super) fn build_year_jump_items_for_row(
        &mut self,
        row_idx: usize,
    ) -> Vec<TimelineYearJump> {
        let active = self.compute_active_year_for_row(row_idx);
        self.build_year_jump_items_with_active(active)
    }

    fn build_year_jump_items_with_active(
        &mut self,
        active: Option<usize>,
    ) -> Vec<TimelineYearJump> {
        if self.year_jumps.len() <= 1 {
            self.active_year_idx = None;
            return Vec::new();
        }
        self.active_year_idx = active;
        self.year_jumps
            .iter()
            .enumerate()
            .map(|(i, (yr, y_off, row_idx))| TimelineYearJump {
                year: SharedString::from(yr.as_str()),
                y_offset: *y_off,
                row_index: *row_idx as i32,
                active: Some(i) == active,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uniform_layout_unifies_folders_and_media_without_back_card() {
        let mut engine = GridLayoutEngine::new(false, 196.0);
        engine.cols = 4;
        engine.card_h = 150.0;
        engine.rebuild(5, 10, &[], false, &[]);

        // Sin tarjeta sintética "Volver": 5 carpetas + 10 archivos = 15 slots en 4 columnas -> 4 filas:
        // - Fila 0: 4 carpetas [0..4]
        // - Fila 1 (mixta): 1 carpeta [4] + 3 archivos [0..3]
        // - Fila 2: 4 archivos [3..7]
        // - Fila 3: 3 archivos [7..10]
        assert_eq!(engine.rows.len(), 4);
        assert!(matches!(
            engine.rows[0],
            RowPlan::TileRow {
                folder_start: 0,
                folder_count: 4,
                media_count: 0,
                ..
            }
        ));
        assert!(matches!(
            engine.rows[1],
            RowPlan::TileRow {
                folder_start: 4,
                folder_count: 1,
                media_start: 0,
                media_count: 3,
                ..
            }
        ));
        assert!(matches!(
            engine.rows[2],
            RowPlan::TileRow {
                folder_count: 0,
                media_start: 3,
                media_count: 4,
                ..
            }
        ));
        assert!(matches!(
            engine.rows[3],
            RowPlan::TileRow {
                folder_count: 0,
                media_start: 7,
                media_count: 3,
                ..
            }
        ));

        assert_eq!(engine.find_media_row(0), Some(1));
        assert_eq!(engine.find_media_row(2), Some(1));
        assert_eq!(engine.find_media_row(3), Some(2));
        assert_eq!(engine.find_media_row(6), Some(2));
        assert_eq!(engine.find_media_row(9), Some(3));
        assert_eq!(engine.find_media_row(10), None);
        assert_eq!(engine.find_media_rows_in_range(1, 8), vec![1, 2, 3]);
        assert_eq!(engine.first_visible_media_row(0.0, 500.0), Some(1));

        // ScrollAnchor en fila mixta apunta a la primera carpeta de esa fila y se restaura tras cambiar columnas
        let row1_y = engine.row_offsets[1];
        let (anchor, sub) = engine.find_anchor_at_offset(row1_y + 10.0);
        assert_eq!(anchor, ScrollAnchor::Folder(4));
        assert!((sub - 10.0).abs() < 0.01);

        engine.cols = 3;
        engine.rebuild(5, 10, &[], false, &[]);
        // Con 3 columnas: fila 0 = carpetas 0..3, fila 1 = carpetas 3..5 + media 0
        assert_eq!(engine.row_for_anchor(&anchor, 10), Some(1));
        assert_eq!(
            engine.row_for_anchor(
                &ScrollAnchor::Media {
                    index: 0,
                    rowid: None,
                },
                10,
            ),
            Some(1)
        );
    }

    #[test]
    fn justified_layout_packs_folders_and_media_in_same_row_without_overflow() {
        let mut engine = GridLayoutEngine::new(true, 196.0);
        engine.usable_w = 1000.0;
        let ratios: Vec<u16> = vec![1500, 1333, 750, 1777, 1000, 1333, 1500, 1200];
        engine.rebuild(2, ratios.len(), &ratios, false, &[]);

        assert_eq!(engine.folder_tile_widths.len(), 2);
        assert_eq!(engine.tile_widths.len(), ratios.len());

        // Con 2 carpetas (4:3 -> ~522px a h=196) y usable_w=1000, las primeras imágenes deben compartir la fila 0
        match engine.rows[0] {
            RowPlan::TileRow {
                folder_start,
                folder_count,
                media_start,
                media_count,
                row_h,
            } => {
                assert_eq!(folder_start, 0);
                assert_eq!(folder_count, 2);
                assert_eq!(media_start, 0);
                assert!(
                    media_count >= 1,
                    "las primeras imágenes deben rellenar el espacio libre junto a las 2 carpetas"
                );
                // Verificar que las carpetas mantienen una relación razonable sin deformarse
                for &fw in &engine.folder_tile_widths {
                    let actual_ratio = fw / row_h;
                    assert!(
                        (actual_ratio - (FOLDER_ASPECT_X1000 as f32 / 1000.0)).abs() < 0.15,
                        "proporción de carpeta fuera de rango: {actual_ratio}"
                    );
                }
            }
            _ => panic!("la fila 0 debe ser TileRow mixta"),
        }

        // Ninguna fila (mixta o solo media) puede desbordar usable_w
        for plan in &engine.rows {
            if let RowPlan::TileRow {
                folder_start,
                folder_count,
                media_start,
                media_count,
                ..
            } = *plan
            {
                let fw: f32 = engine.folder_tile_widths
                    [folder_start..(folder_start + folder_count)]
                    .iter()
                    .sum();
                let mw: f32 = engine.tile_widths[media_start..(media_start + media_count)]
                    .iter()
                    .sum();
                let count = folder_count + media_count;
                let gaps = (count.saturating_sub(1) as f32) * TILE_GAP;
                assert!(fw + mw + gaps <= engine.usable_w + 1.0);
            }
        }

        // Índices multimedia y ScrollAnchor sobre la fila mixta y filas posteriores
        assert_eq!(engine.find_media_row(0), Some(0));
        assert_eq!(
            engine.find_media_rows_in_range(0, ratios.len()).first(),
            Some(&0)
        );
        let (anchor, sub) = engine.find_anchor_at_offset(engine.row_offsets[1] + 5.0);
        assert!(matches!(anchor, ScrollAnchor::Media { .. }));
        engine.usable_w = 680.0;
        engine.rebuild(2, ratios.len(), &ratios, false, &[]);
        assert!(engine.row_for_anchor(&anchor, ratios.len()).is_some());
        assert!(engine.offset_for_anchor(&anchor, sub, ratios.len()) >= 0.0);

        // Solo 2 carpetas sin archivos: fila de cola incompleta mantiene ancho 4:3 sin estirarse a 1000px
        let mut folders_only = GridLayoutEngine::new(true, 196.0);
        folders_only.usable_w = 1000.0;
        folders_only.rebuild(2, 0, &[], false, &[]);
        assert_eq!(folders_only.rows.len(), 1);
        assert_eq!(folders_only.find_media_row(0), None);
        let total_w: f32 = folders_only.folder_tile_widths.iter().sum();
        assert!(
            total_w < 700.0,
            "2 carpetas solas no deben estirarse artificialmente a todo el ancho: {total_w}"
        );
    }

    #[test]
    fn justified_layout_handles_extreme_ratios_and_scroll_anchor_roundtrip() {
        let mut engine = GridLayoutEngine::new(true, 196.0);
        engine.usable_w = 1000.0;
        let ratios: Vec<u16> = vec![
            2850, 480, 1333, 1500, 1777, 750, 1000, 1333, 2000, 1333, 1200, 1500,
        ];
        engine.rebuild(0, ratios.len(), &ratios, false, &[]);

        assert!(!engine.rows.is_empty());
        assert_eq!(engine.tile_widths.len(), ratios.len());
        assert!(engine.tile_widths.iter().all(|&w| w >= 52.0));

        // Anchor at row 1 media start should resolve back after resize
        let (anchor, sub) = engine.find_anchor_at_offset(260.0);
        assert!(matches!(anchor, ScrollAnchor::Media { .. }));
        engine.usable_w = 720.0;
        engine.rebuild(0, ratios.len(), &ratios, false, &[]);
        let restored = engine.offset_for_anchor(&anchor, sub, ratios.len());
        assert!(restored >= 0.0);
    }

    #[test]
    fn uniform_timeline_reserves_year_bar_margin_and_justified_never_overflows() {
        let mut engine = GridLayoutEngine::new(false, 196.0);
        engine.usable_w = 700.0;
        engine.target_col_w = 214.0;
        engine.cols = 3;
        engine.card_w = 226.0;
        engine.card_h = 167.0;
        let buckets = vec![
            TimelineBucket {
                key: "2026-05".to_string(),
                count: 6,
            },
            TimelineBucket {
                key: "2025-05".to_string(),
                count: 6,
            },
        ];
        engine.rebuild(0, 12, &[], true, &buckets);
        let row_usable_w = 700.0 - 58.0;
        for plan in &engine.rows {
            if let RowPlan::TileRow { media_count, .. } = plan {
                let row_w = (*media_count as f32) * engine.effective_card_w
                    + ((*media_count).saturating_sub(1) as f32) * TILE_GAP;
                assert!(row_w <= row_usable_w + 1.0);
            }
        }

        // Justified row with extreme narrow ratios must not overflow usable_w
        let mut jeng = GridLayoutEngine::new(true, 196.0);
        jeng.usable_w = 320.0;
        let narrow_ratios = vec![200u16; 10];
        jeng.rebuild(0, narrow_ratios.len(), &narrow_ratios, false, &[]);
        for plan in &jeng.rows {
            if let RowPlan::TileRow {
                media_start,
                media_count,
                ..
            } = plan
            {
                let sum_w: f32 = jeng.tile_widths[*media_start..(*media_start + *media_count)]
                    .iter()
                    .sum();
                let gaps = ((*media_count).saturating_sub(1) as f32) * TILE_GAP;
                assert!(sum_w + gaps <= jeng.usable_w + 1.0);
            }
        }
    }

    #[test]
    fn timeline_layout_computes_year_jumps_and_active_year() {
        let mut engine = GridLayoutEngine::new(false, 196.0);
        engine.cols = 3;
        engine.card_h = 150.0;
        let buckets = vec![
            TimelineBucket {
                key: "2026-05".to_string(),
                count: 6,
            },
            TimelineBucket {
                key: "2025-11".to_string(),
                count: 3,
            },
        ];
        engine.rebuild(0, 9, &[], true, &buckets);

        let jumps = engine.build_year_jump_items(0.0);
        assert_eq!(jumps.len(), 2);
        assert_eq!(jumps[0].year.as_str(), "2026");
        assert_eq!(jumps[0].row_index, 0);
        assert!(jumps[0].active);
        assert_eq!(jumps[1].year.as_str(), "2025");
        assert_eq!(jumps[1].row_index, 3);
        assert!(!jumps[1].active);

        let y2025 = jumps[1].y_offset;
        assert_eq!(engine.compute_active_year_idx(-y2025), Some(1));
        assert_eq!(engine.compute_active_year_for_row(3), Some(1));
        assert_eq!(engine.row_at_offset(y2025 + 1.0), Some(3));
        assert_eq!(
            engine.row_for_anchor(
                &ScrollAnchor::Media {
                    index: 6,
                    rowid: None,
                },
                9,
            ),
            Some(4)
        );
    }

    #[test]
    fn incomplete_tail_never_overflows_and_strict_visibility_has_no_overscan() {
        let mut jeng = GridLayoutEngine::new(true, 152.0);
        jeng.usable_w = 500.0;
        let narrow_tail = vec![200u16; 9];
        jeng.rebuild(0, narrow_tail.len(), &narrow_tail, false, &[]);
        for plan in &jeng.rows {
            if let RowPlan::TileRow {
                media_start,
                media_count,
                ..
            } = plan
            {
                let sum_w: f32 = jeng.tile_widths[*media_start..(*media_start + *media_count)]
                    .iter()
                    .sum();
                let gaps = ((*media_count).saturating_sub(1) as f32) * TILE_GAP;
                assert!(
                    sum_w + gaps <= jeng.usable_w + 1.0,
                    "overflow: {} + {} > {}",
                    sum_w,
                    gaps,
                    jeng.usable_w
                );
            }
        }

        // Strict visibility and bottom anchor clamp
        let mut eng = GridLayoutEngine::new(false, 196.0);
        eng.cols = 4;
        eng.card_h = 150.0;
        eng.rebuild(0, 120, &[], false, &[]); // 30 rows, 162px each
        let scroll_y = -(162.0 * 15.0);
        let first_vis = eng.first_visible_media_row(scroll_y, 500.0);
        assert_eq!(first_vis, Some(15));
        assert!(eng.is_row_fully_visible(15, scroll_y, 500.0));
        assert!(!eng.is_row_fully_visible(2, scroll_y, 500.0));
        assert!(!eng.is_row_fully_visible(22, scroll_y, 500.0));

        // Offset past total_height must still return last anchor, not None
        let (bottom_anchor, _) = eng.find_anchor_at_offset(eng.total_height() + 100.0);
        assert!(matches!(bottom_anchor, ScrollAnchor::Media { .. }));
    }
}
