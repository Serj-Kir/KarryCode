use super::{
    clip,
    input::{HitMap, HitTarget},
    layout::{OVERVIEW_MIN_COLS, Rect},
    put_line,
    render::{self, Line, Style},
};
use crate::native::work_plan::StepSummary;
use std::{io, path::PathBuf};
use unicode_width::UnicodeWidthStr;

/// Returns whether the side overview rail is shown for the current user preference and width.
pub(in crate::native) fn visible(wanted: bool, cols: u16) -> bool {
    wanted && cols >= OVERVIEW_MIN_COLS
}

#[derive(Clone, Debug, Default)]
pub(in crate::native) struct OverviewData {
    pub project: String,
    pub goal: String,
    pub steps: Vec<StepSummary>,
    pub changes: Vec<(PathBuf, Option<(usize, usize)>)>,
}

/// Renders the right-hand overview rail (`28` columns on wide screens) into `out`
/// and registers hit targets for toggling, tasks, changes, and context.
pub(in crate::native) fn draw_rail(
    out: &mut Vec<u8>,
    rail: Rect,
    data: &OverviewData,
    context_percent: Option<u64>,
    hovered_id: Option<u64>,
    hits: &mut HitMap,
) -> io::Result<()> {
    if rail.w < 12 || rail.h < 6 {
        return Ok(());
    }
    let w = usize::from(rail.w);
    let inner_x = rail.x + 3;
    let inner_w = w.saturating_sub(4);
    let surf = Style::plain().with_bg(render::SURFACE);
    let hover_bg = Style::plain().with_bg(render::CHIP_BG);
    let hover_brand = Style::brand().with_bg(render::CHIP_BG).bold();
    let fg = Style::fg(render::FG).with_bg(render::SURFACE);
    let dim = Style::dim().with_bg(render::SURFACE);
    let focus = Style::brand().with_bg(render::SURFACE);
    let add = Style::fg(render::ADD).with_bg(render::SURFACE);
    let del = Style::fg(render::DEL).with_bg(render::SURFACE);
    let track = Style::fg(render::LINE).with_bg(render::SURFACE);

    // Paint the entire rail background cleanly with SURFACE (#1D2025).
    let blank = Line::of(" ".repeat(w), surf);
    for row in 0..rail.h {
        put_line(
            out,
            usize::from(rail.x),
            usize::from(rail.y + row),
            &blank,
            w,
        )?;
    }

    // Header row y = 0: "Обзор  ‹"
    let header_text = tr!("Обзор  ‹", "Overview  ‹");
    let header_hov = hovered_id == Some(4001);
    let header_line = if header_hov {
        let mut l = Line::of(format!(" {header_text} "), hover_brand);
        l.pad_to(inner_w, hover_bg);
        l
    } else {
        Line::of(header_text, fg.bold())
    };
    put_line(
        out,
        usize::from(if header_hov {
            inner_x.saturating_sub(1)
        } else {
            inner_x
        }),
        usize::from(rail.y),
        &header_line,
        if header_hov { inner_w + 1 } else { inner_w },
    )?;
    hits.push(
        Rect::new(rail.x, rail.y, rail.w, 1),
        4001,
        HitTarget::OverviewToggle,
    );

    let footer_top = rail.bottom().saturating_sub(3);
    let mut cursor_y = rail.y + 2;

    if !data.steps.is_empty() && cursor_y + 2 < footer_top {
        let done = data.steps.iter().filter(|s| s.done).count();
        let total = data.steps.len();
        let tasks_hov = hovered_id.is_some_and(|id| (4010..=4049).contains(&id));
        let mut head = Line::of(
            tr!("Задачи", "Tasks"),
            if tasks_hov { hover_brand } else { fg.bold() },
        );
        let count_text = format!("{done} / {total}");
        let pad_to = inner_w.saturating_sub(count_text.width());
        head.pad_to(pad_to, if tasks_hov { hover_bg } else { surf });
        head.push(
            count_text,
            if tasks_hov {
                Style::brand().with_bg(render::CHIP_BG)
            } else {
                dim
            },
        );
        put_line(
            out,
            usize::from(inner_x),
            usize::from(cursor_y),
            &head,
            inner_w,
        )?;
        hits.push(
            Rect::new(rail.x, cursor_y, rail.w, 1),
            4010,
            HitTarget::OverviewTasks,
        );
        cursor_y += 1;

        // Segmented progress bar under Tasks
        if cursor_y < footer_top {
            let mut bar = Line::new();
            let segs = total.clamp(1, 6);
            let seg_w = (inner_w.saturating_sub(segs - 1) / segs).max(2);
            for i in 0..segs {
                let filled = i * total < done * segs;
                bar.push("━".repeat(seg_w), if filled { add } else { track });
                if i + 1 < segs {
                    bar.push(" ", surf);
                }
            }
            put_line(
                out,
                usize::from(inner_x),
                usize::from(cursor_y),
                &bar,
                inner_w,
            )?;
            hits.push(
                Rect::new(rail.x, cursor_y, rail.w, 1),
                4011,
                HitTarget::OverviewTasks,
            );
            cursor_y += 2;
        }

        // Individual steps with ✓ / ◉ / ○ and vertical connectors
        let max_steps = usize::from(footer_top.saturating_sub(cursor_y)) / 2;
        let shown_steps = data.steps.len().min(max_steps.max(1));
        for (idx, step) in data.steps.iter().take(shown_steps).enumerate() {
            if cursor_y >= footer_top {
                break;
            }
            let (glyph, glyph_style, title_style) = if step.done {
                ("✓", add, dim)
            } else if step.active {
                ("◉", focus, fg.bold())
            } else {
                ("○", dim, dim)
            };
            let mut row = Line::of(glyph, glyph_style);
            row.push("  ", surf);
            row.push(clip(&step.title, inner_w.saturating_sub(3)), title_style);
            put_line(
                out,
                usize::from(inner_x),
                usize::from(cursor_y),
                &row,
                inner_w,
            )?;
            hits.push(
                Rect::new(rail.x, cursor_y, rail.w, 1),
                4020 + idx as u64,
                HitTarget::OverviewTasks,
            );
            cursor_y += 1;
            if idx + 1 < shown_steps && cursor_y < footer_top {
                put_line(
                    out,
                    usize::from(inner_x),
                    usize::from(cursor_y),
                    &Line::of("│", track),
                    1,
                )?;
                cursor_y += 1;
            }
        }
        cursor_y += 1;
    }

    if !data.changes.is_empty() && cursor_y + 1 < footer_top {
        let changes_hov = hovered_id.is_some_and(|id| (4050..=4069).contains(&id));
        let mut head = Line::of(
            tr!("Изменения", "Changes"),
            if changes_hov { hover_brand } else { fg.bold() },
        );
        if changes_hov {
            head.pad_to(inner_w, hover_bg);
        }
        put_line(
            out,
            usize::from(inner_x),
            usize::from(cursor_y),
            &head,
            inner_w,
        )?;
        hits.push(
            Rect::new(rail.x, cursor_y, rail.w, 1),
            4050,
            HitTarget::OverviewChanges,
        );
        cursor_y += 1;
        for (idx, (path, counts)) in data.changes.iter().enumerate() {
            if cursor_y >= footer_top {
                break;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let mut row = Line::new();
            if let Some((plus, minus)) = counts {
                let plus_s = format!("+{plus}");
                let minus_s = format!("−{minus}");
                let stats_w = plus_s.width() + 2 + minus_s.width() + 1;
                let name_w = inner_w.saturating_sub(stats_w).max(6);
                row.push(clip(&name, name_w), dim);
                row.pad_to(inner_w.saturating_sub(stats_w - 1), surf);
                row.push(plus_s, add);
                row.push("  ", surf);
                row.push(minus_s, del);
            } else {
                row.push(clip(&name, inner_w), dim);
            }
            put_line(
                out,
                usize::from(inner_x),
                usize::from(cursor_y),
                &row,
                inner_w,
            )?;
            hits.push(
                Rect::new(rail.x, cursor_y, rail.w, 1),
                4060 + idx as u64,
                HitTarget::OverviewChanges,
            );
            cursor_y += 1;
        }
    } else if data.steps.is_empty() && cursor_y + 2 < footer_top {
        // Honest idle overview: show actual workspace folder, clickable to open /cd.
        let folder_hov = hovered_id == Some(4070);
        put_line(
            out,
            usize::from(inner_x),
            usize::from(cursor_y),
            &Line::of(
                tr!("Рабочая папка", "Workspace"),
                if folder_hov {
                    Style::brand().with_bg(render::SURFACE)
                } else {
                    dim
                },
            ),
            inner_w,
        )?;
        let mut proj = Line::of(
            clip(&data.project, inner_w),
            if folder_hov { hover_brand } else { fg.bold() },
        );
        if folder_hov {
            proj.pad_to(inner_w, hover_bg);
        }
        put_line(
            out,
            usize::from(inner_x),
            usize::from(cursor_y + 2),
            &proj,
            inner_w,
        )?;
        hits.push(
            Rect::new(rail.x, cursor_y, rail.w, 3),
            4070,
            HitTarget::OverviewFolder,
        );
    }

    // Bottom Context readout + progress bar
    if footer_top >= rail.y + 2 {
        let ctx_hov = hovered_id == Some(4090);
        let pct_label = context_percent.map_or("—".to_owned(), |p| format!("{}%", p.min(100)));
        let mut ctx_line = Line::of(
            tr!("Контекст", "Context"),
            if ctx_hov { hover_brand } else { dim },
        );
        let pad_to = inner_w.saturating_sub(pct_label.width());
        ctx_line.pad_to(pad_to, if ctx_hov { hover_bg } else { surf });
        ctx_line.push(pct_label, if ctx_hov { hover_brand } else { focus });
        put_line(
            out,
            usize::from(inner_x),
            usize::from(footer_top),
            &ctx_line,
            inner_w,
        )?;
        let bar_w = inner_w.min(22);
        let fill = context_percent
            .map(|p| ((p.min(100) as usize) * bar_w + 50) / 100)
            .unwrap_or(0)
            .min(bar_w);
        let mut bar = Line::new();
        if fill > 0 {
            bar.push("━".repeat(fill), focus);
        }
        if bar_w > fill {
            bar.push("─".repeat(bar_w - fill), track);
        }
        put_line(
            out,
            usize::from(inner_x),
            usize::from(footer_top + 1),
            &bar,
            inner_w,
        )?;
        hits.push(
            Rect::new(rail.x, footer_top, rail.w, 2),
            4090,
            HitTarget::OverviewContext,
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui12_10_access() {
        use crate::native::permissions::Mode;
        assert_eq!(Mode::ALL.map(|m| m.label()), ["Ask", "Auto", "Full Access"]);
        assert_eq!(Mode::default().identifier(), "auto");
        assert_eq!(
            [99, 100, 99, 120].map(|w| visible(true, w)),
            [false, true, false, true]
        );
        assert!(!visible(false, 120));
    }
}
