//! 可复用的小控件：实心按钮、卡片框、开关行、汉堡菜单贴图。

use super::theme::*;

/// 实心底色按钮（蓝底板「新增挂载」「提交」、红底板「删除」）。
/// 自己画是为了让悬停/按下能换挡，egui 的 Button::fill 一旦写死就不会随交互变。
pub(crate) struct SolidButton {
    text: String,
    size: egui::Vec2,
    base: egui::Color32,
    hover: egui::Color32,
    pressed: egui::Color32,
}

impl SolidButton {
    pub(crate) fn primary(text: &str, size: egui::Vec2) -> Self {
        Self {
            text: text.to_string(),
            size,
            base: UI_BLUE,
            hover: UI_BLUE_HOVER,
            pressed: UI_BLUE_DARK,
        }
    }
    pub(crate) fn danger(text: &str, size: egui::Vec2) -> Self {
        Self {
            text: text.to_string(),
            size,
            base: UI_DANGER,
            hover: UI_DANGER_HOVER,
            pressed: UI_DANGER,
        }
    }
}

impl egui::Widget for SolidButton {
    fn ui(self, ui: &mut egui::Ui) -> egui::Response {
        let (rect, resp) = ui.allocate_exact_size(self.size, egui::Sense::click());
        if ui.is_rect_visible(rect) {
            let fill = if resp.is_pointer_button_down_on() {
                self.pressed
            } else if resp.hovered() {
                self.hover
            } else {
                self.base
            };
            let p = ui.painter();
            p.rect_filled(rect, 6.0, fill);
            p.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                &self.text,
                egui::FontId::proportional(15.0),
                egui::Color32::WHITE,
            );
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        resp
    }
}

/// 白色卡片：主窗口里每个挂载条目一张
pub(crate) fn card_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(UI_CARD)
        .stroke(egui::Stroke::new(1.0_f32, UI_BORDER))
        .rounding(egui::Rounding::same(8.0))
        .inner_margin(egui::Margin::symmetric(12.0, 10.0))
        // 一层很淡的投影，让白卡片从浅灰底上浮起来
        .shadow(egui::epaint::Shadow {
            offset: egui::vec2(0.0, 1.0),
            blur: 6.0,
            spread: 0.0,
            color: egui::Color32::from_black_alpha(10),
        })
}

/// 仿 iOS 的滑动开关：整块可点，带滑动动画
pub(crate) fn toggle(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let size = egui::vec2(38.0, 20.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    let bg = if *on {
        SWITCH_BLUE
    } else {
        egui::Color32::from_rgb(0xD3, 0xD7, 0xDD)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, size.y * 0.5, bg);
    let r = size.y * 0.5 - 2.5;
    let x = egui::lerp((rect.left() + size.y * 0.5)..=(rect.right() - size.y * 0.5), t);
    painter.circle_filled(egui::pos2(x, rect.center().y), r, egui::Color32::WHITE);
    resp
}

/// 一行「文字 …… 开关 开/关」，开关统一贴右
pub(crate) fn toggle_row(ui: &mut egui::Ui, text: &str, on: &mut bool) -> bool {
    // 菜单弹层默认是纵向布局，这里自己开一行，保证「文字 开关 开/关」在一行
    // 文字列固定宽度，短的那行补空格，两行开关才能对齐
    pub(crate) const LABEL_W: f32 = 104.0;
    pub(crate) const GAP: f32 = 6.0;
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let left = ui.cursor().min.x;
        ui.label(text);
        let switch_x = (left + LABEL_W).max(ui.cursor().min.x + GAP);
        if switch_x > ui.cursor().min.x {
            ui.add_space(switch_x - ui.cursor().min.x);
        }
        changed = toggle(ui, on).changed();
        ui.add_space(8.0);
        ui.label(if *on { "开" } else { "关" });
    });
    changed
}

/// 菜单按钮用的三横杆图标，运行时画进一张 28×28 的纹理
pub(crate) fn hamburger_texture(ctx: &egui::Context) -> egui::TextureHandle {
    let w = 28usize;
    let h = 28usize;
    let mut pixels = vec![egui::Color32::TRANSPARENT; w * h];
    // 三条横杆跟按钮文字同一个灰，不再用彩色
    let gray = egui::Color32::from_rgb(120, 120, 125);
    let bars = [gray; 3];
    let bar_w = 22usize;
    let bar_h = 5usize;
    let gap = 3usize;
    let total_h = bar_h * 3 + gap * 2;
    let x0 = (w - bar_w) / 2;
    let y0 = (h - total_h) / 2;
    for (i, color) in bars.iter().enumerate() {
        let top = y0 + i * (bar_h + gap);
        for y in top..top + bar_h {
            for x in x0..x0 + bar_w {
                pixels[y * w + x] = *color;
            }
        }
    }
    let image = egui::ColorImage {
        size: [w, h],
        pixels,
    };
    ctx.load_texture("hamburger", image, egui::TextureOptions::LINEAR)
}

