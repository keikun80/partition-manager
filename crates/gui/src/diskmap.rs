//! Horizontal disk map: partitions and free space drawn to scale (with a
//! minimum width so tiny partitions stay visible and clickable).

use eframe::egui::{Align2, Color32, CornerRadius, FontId, Rect, Sense, Stroke, StrokeKind, Ui, pos2, vec2};
use exfat_app::disks::DiskEntry;
use exfat_app::format::human;

const MIB: u64 = 1 << 20;
const BAR_HEIGHT: f32 = 46.0;

#[derive(Clone, Copy)]
enum Seg {
    Part(usize),
    Free { start: u64, len: u64 },
}

fn segments(d: &DiskEntry) -> Vec<(Seg, u64)> {
    let mut out = Vec::new();
    let mut cursor = 0u64;
    for (i, p) in d.partitions.iter().enumerate() {
        if p.start > cursor + MIB {
            out.push((Seg::Free { start: cursor, len: p.start - cursor }, p.start - cursor));
        }
        out.push((Seg::Part(i), p.length));
        cursor = cursor.max(p.end());
    }
    if d.size > cursor + MIB {
        out.push((Seg::Free { start: cursor, len: d.size - cursor }, d.size - cursor));
    }
    out
}

/// Widths proportional to size, but at least `min` pixels each.
fn widths(sizes: &[u64], total_w: f32, min: f32) -> Vec<f32> {
    let total: u64 = sizes.iter().sum::<u64>().max(1);
    let raw: Vec<f32> = sizes.iter().map(|&s| s as f32 / total as f32 * total_w).collect();
    let small: Vec<bool> = raw.iter().map(|&w| w < min).collect();
    let fixed = small.iter().filter(|&&s| s).count() as f32 * min;
    let big_raw: f32 = raw.iter().zip(&small).filter(|(_, s)| !**s).map(|(w, _)| *w).sum();
    let scale = if big_raw > 0.0 { ((total_w - fixed) / big_raw).max(0.0) } else { 0.0 };
    raw.iter().zip(&small).map(|(&w, &s)| if s { min } else { w * scale }).collect()
}

fn part_color(fs: &str, dark: bool) -> Color32 {
    match (fs.starts_with("exFAT"), dark) {
        (true, true) => Color32::from_rgb(52, 110, 200),
        (true, false) => Color32::from_rgb(70, 130, 220),
        (false, true) => Color32::from_rgb(85, 92, 105),
        (false, false) => Color32::from_rgb(150, 158, 170),
    }
}

/// Draws one disk. Returns the partition number that was clicked, if any.
/// `selected` is the selected partition number; when `grow` is set, the free
/// space right after it is highlighted as the area the volume will grow into.
pub fn disk_map(ui: &mut Ui, d: &DiskEntry, selected: Option<u32>, grow: bool) -> Option<u32> {
    let dark = ui.visuals().dark_mode;
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), BAR_HEIGHT), Sense::hover());
    let segs = segments(d);
    let ws = widths(&segs.iter().map(|s| s.1).collect::<Vec<_>>(), rect.width(), 30.0);
    let painter = ui.painter_at(rect);
    let free_bg = if dark { Color32::from_gray(40) } else { Color32::from_gray(228) };
    let stripe = if dark { Color32::from_gray(55) } else { Color32::from_gray(210) };
    let grow_color = Color32::from_rgb(60, 170, 90);
    let mut clicked = None;
    let mut x = rect.left();
    let mut prev_selected = false;

    for (i, ((seg, _), w)) in segs.iter().zip(&ws).enumerate() {
        let r = Rect::from_min_size(pos2(x, rect.top()), vec2(*w, rect.height())).shrink2(vec2(1.0, 0.0));
        x += w;
        let resp = ui.interact(r, ui.id().with(("seg", d.number, i)), Sense::click());
        match *seg {
            Seg::Part(pi) => {
                let p = &d.partitions[pi];
                let is_sel = selected == Some(p.number);
                let mut fill = part_color(p.fs, dark);
                if resp.hovered() {
                    fill = fill.gamma_multiply(1.15);
                }
                painter.rect_filled(r, CornerRadius::same(4), fill);
                if is_sel {
                    painter.rect_stroke(r, CornerRadius::same(4), Stroke::new(3.0_f32, ui.visuals().selection.stroke.color), StrokeKind::Inside);
                }
                let mount = p.mount_points.first().map(|m| m.trim_end_matches('\\').to_string()).unwrap_or_default();
                let line1 = format!("{} {}", mount, p.fs).trim().to_string();
                if r.width() > 70.0 {
                    let clip = painter.with_clip_rect(r.shrink(3.0));
                    clip.text(r.center() - vec2(0.0, 8.0), Align2::CENTER_CENTER, &line1, FontId::proportional(13.0), Color32::WHITE);
                    clip.text(r.center() + vec2(0.0, 9.0), Align2::CENTER_CENTER, human(p.length), FontId::proportional(11.0), Color32::from_white_alpha(210));
                }
                let tip = format!(
                    "파티션 {} · {}\n{} · {}\n시작 {} · 뒤쪽 빈 공간 {}",
                    p.number,
                    human(p.length),
                    p.fs,
                    p.type_label,
                    human(p.start),
                    if p.free_after > 0 { human(p.free_after) } else { "없음".into() }
                );
                if resp.on_hover_text(tip).clicked() {
                    clicked = Some(p.number);
                }
                prev_selected = is_sel;
            }
            Seg::Free { start, len } => {
                let growing = grow && prev_selected;
                painter.rect_filled(r, CornerRadius::same(4), if growing { grow_color.gamma_multiply(0.35) } else { free_bg });
                // Diagonal hatching marks unallocated space.
                let clip = painter.with_clip_rect(r);
                let mut sx = r.left() - r.height();
                while sx < r.right() {
                    clip.line_segment(
                        [pos2(sx, r.bottom()), pos2(sx + r.height(), r.top())],
                        Stroke::new(1.0_f32, if growing { grow_color.gamma_multiply(0.6) } else { stripe }),
                    );
                    sx += 9.0;
                }
                if growing {
                    painter.rect_stroke(r, CornerRadius::same(4), Stroke::new(2.0_f32, grow_color), StrokeKind::Inside);
                }
                if r.width() > 70.0 {
                    let label = if growing { format!("+{} 확장", human(len)) } else { format!("빈 공간 {}", human(len)) };
                    let color = if growing { if dark { Color32::from_rgb(150, 230, 160) } else { Color32::from_rgb(20, 110, 40) } } else { ui.visuals().weak_text_color() };
                    painter.with_clip_rect(r.shrink(3.0)).text(r.center(), Align2::CENTER_CENTER, label, FontId::proportional(12.0), color);
                }
                resp.on_hover_text(format!("할당되지 않은 공간 {}\n시작 {}", human(len), human(start)));
                prev_selected = false;
            }
        }
    }
    clicked
}

#[cfg(test)]
mod tests {
    use super::widths;

    #[test]
    fn widths_respect_minimum_and_total() {
        let w = widths(&[1, 1000, 100_000], 600.0, 30.0);
        assert!(w[0] >= 30.0 && w[1] >= 30.0);
        assert!((w.iter().sum::<f32>() - 600.0).abs() < 0.5);
    }
}
