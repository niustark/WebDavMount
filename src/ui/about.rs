//! 「关于」窗口：软件信息与发布页入口。

use crate::App;
use crate::update;
use crate::{APP_VERSION, GITHUB_ICON_RGBA, GITHUB_ICON_SIZE, GITHUB_REPO};

impl App {
    /// 「关于」窗口：软件名 / 版本号 / 点击打开的 GitHub 图标
    pub(crate) fn about_ui(&mut self, ctx: &egui::Context) {
        if !self.show_about {
            return;
        }
        let mut open = true;
        egui::Window::new("关于")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(196.0);
                ui.vertical_centered(|ui| {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("WebDAV 挂载盘").size(20.0).strong());
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(format!("版本 {}", APP_VERSION))
                            .size(14.0)
                            .color(egui::Color32::from_gray(110)),
                    );
                    ui.add_space(14.0);

                    // GitHub 图标：用官方猫标位图（128px RGBA 内嵌），悬停显示仓库地址，点一下打开
                    if self.github_icon.is_none() {
                        let image = egui::ColorImage::from_rgba_unmultiplied(
                            [GITHUB_ICON_SIZE as usize, GITHUB_ICON_SIZE as usize],
                            GITHUB_ICON_RGBA,
                        );
                        self.github_icon = Some(ctx.load_texture(
                            "github-mark",
                            image,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                    let icon = self.github_icon.clone();
                    let (rect, response) =
                        ui.allocate_exact_size(egui::vec2(52.0, 52.0), egui::Sense::click());
                    let response = response.on_hover_text(format!("打开 GitHub 仓库\n{}", GITHUB_REPO));
                    if response.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if let Some(texture) = icon {
                        // 悬停时淡淡垫一层圆角底色，看着像可以点的按钮
                        if response.hovered() {
                            ui.painter().rect_filled(
                                rect.expand(5.0),
                                10.0,
                                egui::Color32::from_gray(238),
                            );
                        }
                        ui.painter().image(
                            texture.id(),
                            rect,
                            egui::Rect::from_min_max(
                                egui::pos2(0.0, 0.0),
                                egui::pos2(1.0, 1.0),
                            ),
                            egui::Color32::WHITE,
                        );
                    }
                    if response.clicked() {
                        let _ = update::open_url(GITHUB_REPO);
                    }

                    ui.add_space(12.0);
                });
            });
        if !open {
            self.show_about = false;
        }
    }
}

