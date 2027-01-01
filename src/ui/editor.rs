//! 「挂载盘设置」弹窗：新增/编辑一条挂载配置的全部绘制逻辑。

use crate::App;
use crate::config::save_config;
use crate::fs::clear_caches;
use crate::{normalize_webdav_url};
use std::time::Instant;
use crate::config::available_drives;
use crate::dav::AuthMode;
use crate::tray;
use crate::RED;
use super::theme::*;
use super::widgets::*;

impl App {
    pub(crate) fn editor_ui(&mut self, ctx: &egui::Context) {
        if !self.show_editor {
            return;
        }
        let Some(edit) = self.editing.as_mut() else {
            return;
        };
        let mut save = false;
        let mut cancel = false;
        let mut drives = available_drives();
        if !drives.contains(&edit.drive_letter) {
            drives.push(edit.drive_letter);
            drives.sort_unstable();
        }

        // 位置分两步定：先 anchor 估，量到真实尺寸后再用 fixed_pos 钉死。
        // 直接在第一帧把位置钉死会歪——那一帧 egui 还没量过这个窗口的大小，
        // anchor 是按默认尺寸算的，估出来的左上角根本不是真正的居中点；
        // 而第二次打开时 egui 已经记住了尺寸，所以看起来「再点一下就居中了」。
        let screen = ctx.screen_rect();
        let screen_ok = screen.width() > 200.0 && screen.height() > 150.0;
        // DPI 变化（把窗口拖到另一块缩放不同的显示器）会改主窗口的逻辑尺寸，
        // 这时之前钉的位置就偏了，需要按新尺寸重新居中
        let screen_moved = self.editor_screen.is_some_and(|s| s != screen.size());
        if screen_moved && screen_ok {
            self.editor_pos = None;
        }
        let mut win = egui::Window::new("挂载盘设置")
            .collapsible(false)
            .resizable(false);
        win = match self.editor_pos {
            Some(p) => win.fixed_pos(p),
            // 尺寸还没量到之前先交给 anchor 每帧重算：尺寸一变位置跟着修正，
            // 不会像 fixed_pos 那样把第一次估歪的坐标固定住
            None if screen_ok => win.anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO),
            None => win,
        };
        let shown = win.show(ctx, |ui| {
                // 内容列宽：URL 框、账号密码行、盘符下拉框统一用它，保证左右对齐
                let field_w = 360.0;
                // 统一控件高度：下拉框按 interact_size.y 撑高
                ui.spacing_mut().interact_size.y = 26.0;
                // 宽度定死：只设 min_width 时窗口会按每帧内容宽度重新裁一次，
                // 配合 anchor 居中就表现为整窗左右来回晃，set_width 同时压住上限
                ui.set_width(field_w + 40.0);
                let spacing = ui.spacing().item_spacing.x;
                // 量出「账号」「密码」标签的宽度，后面几行都按这套尺寸排版，
                // 使盘符下拉、URL 输入框与账号/密码输入框左右两端完全对齐
                let label_w = |ui: &egui::Ui, text: &str| {
                    let font = egui::TextStyle::Body.resolve(ui.style());
                    ui.painter()
                        .layout_no_wrap(text.to_owned(), font, egui::Color32::WHITE)
                        .size()
                        .x
                };
                let l1 = label_w(ui, "账号");
                let l2 = label_w(ui, "密码");
                let input_w = ((field_w - l1 - l2 - spacing * 3.0) / 2.0).max(70.0);
                // 账号输入框的左缩进 = 账号标签宽 + 一个间距
                let indent = l1 + spacing;
                // 单列输入框宽度：从账号输入框左端一直铺到密码输入框右端。
                // 公式里算上「密码」标签前后的两个间距，URL 框右边缘才能和密码框右边缘
                // 落在同一条竖线上（之前少算一个间距，右边缘差 8px）
                let col_w = input_w * 2.0 + spacing * 2.0 + l2;
                let row_h = 26.0;
                // 名称框和盘符下拉统一用这个外宽：输入框靠 add_sized 精确占位，
                // 下拉靠 ComboBox::width（它算出来的外宽正好等于给它的数），两边才能真对齐
                const FIELD_W: f32 = 196.0;
                const FIELD_H: f32 = 30.0;
                // 名称输入框的实际矩形，盘符下拉要跟它等宽、左端对齐
                let mut name_rect = egui::Rect::NOTHING;
                ui.horizontal(|ui| {
                    ui.label("名称");
                    let name_edit = ui.add_sized(
                        [FIELD_W, FIELD_H],
                        egui::TextEdit::singleline(&mut edit.name)
                            .margin(egui::Margin::symmetric(6.0, 6.0)),
                    );
                    name_rect = name_edit.rect;
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.checkbox(&mut edit.auto_mount, "程序启动时自动挂载");
                    });
                });
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label("盘符");
                    // 下拉框跟上一行的「名称」输入框等宽、左端对齐。
                    // add_space 之前布局已经自动推进了一个 item_spacing.x，
                    // 所以这里要把这 8 扣掉，否则下拉整体比名称框右移 8，右边缘对不上
                    let spacing_x = ui.spacing().item_spacing.x;
                    let has_name = name_rect.width() > 1.0;
                    let gap = if has_name {
                        (name_rect.min.x - ui.cursor().min.x - spacing_x).max(0.0)
                    } else {
                        (indent - label_w(ui, "盘符") - spacing_x).max(0.0)
                    };
                    // 宽度直接跟着名称框的实际外框走（ComboBox 的 width 就是外框宽），
                    // 这样不管 TextEdit 实际算出多少，两边一定等宽
                    let combo_w = if has_name { name_rect.width() } else { col_w };
                    ui.add_space(gap);
                    let combo_out = egui::ComboBox::from_id_salt("drive")
                        .selected_text(if edit.auto_drive {
                            "自动选择".to_string()
                        } else {
                            format!("{}:", edit.drive_letter)
                        })
                        .width(combo_w)
                        .show_ui(ui, |ui| {
                            combo_selection_style(ui);
                            if ui.selectable_label(edit.auto_drive, "自动选择").clicked() {
                                edit.auto_drive = true;
                            }
                            for c in drives {
                                if ui
                                    .selectable_label(
                                        !edit.auto_drive && edit.drive_letter == c,
                                        format!("{}:", c),
                                    )
                                    .clicked()
                                {
                                    edit.auto_drive = false;
                                    edit.drive_letter = c;
                                }
                            }
                        });
                    // 一次性量一下两个框的实际矩形，写进 tray.log，方便核对是否真对齐
                    {
                        static ONCE: std::sync::Once = std::sync::Once::new();
                        let r = combo_out.response.rect;
                        ONCE.call_once(|| {
                            tray::log(&format!(
                                "[layout] name {:.1}..{:.1} (w {:.1}) | combo {:.1}..{:.1} (w {:.1})",
                                name_rect.min.x,
                                name_rect.max.x,
                                name_rect.width(),
                                r.min.x,
                                r.max.x,
                                r.width()
                            ));
                        });
                    }
                });
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label("WebDAV 服务器地址");
                    // 证书开关收进这一行的右侧（原来独占一行，太占高度）。
                    // 提示要挂在每个控件自己身上：挂在整行上会被子控件挡住，
                    // egui 只把 hover 给最上层那个 widget
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        const TIP: &str = "给自签名 / 不受信任证书的服务器放行，例如群晖 5006 的自签 HTTPS。\n\
                                            只对这一个挂载生效，提交后需要重新挂载才会用上。\n\
                                            打开后不再校验证书，公网盘不要开。";
                        ui.label(if edit.allow_bad_cert { "开" } else { "关" })
                            .on_hover_text(TIP);
                        toggle(ui, &mut edit.allow_bad_cert).on_hover_text(TIP);
                        ui.label("允许不受信任的证书").on_hover_text(TIP);
                    });
                });
                ui.horizontal(|ui| {
                    ui.add_space(indent);
                    ui.add_sized(
                        [col_w, row_h],
                        egui::TextEdit::singleline(&mut edit.webdav_url)
                            .hint_text("例：https://主机:端口/路径")
                            .margin(egui::Margin::symmetric(6.0, 4.0)),
                    );
                });
                // 认证方式：界面上直接选，不用再手改 config.json。
                // 右侧边缘跟上面 URL 框同一条竖线（标签宽了就把下拉框相应收窄）
                ui.horizontal(|ui| {
                    ui.label("认证方式");
                    let lw = label_w(ui, "认证方式");
                    let combo_w = (col_w - (lw - l1)).max(120.0);
                    let current = AuthMode::parse(&edit.auth);
                    egui::ComboBox::from_id_salt("auth_mode")
                        .selected_text(current.label())
                        .width(combo_w)
                        .show_ui(ui, |ui| {
                            combo_selection_style(ui);
                            for mode in AuthMode::ALL.iter() {
                                let tip = match mode {
                                    AuthMode::Basic => "最常见的 WebDAV 认证，123 网盘、坚果云、群晖都用它",
                                    AuthMode::Digest => "先收 401 再按质询算摘要，支持 MD5 / MD5-sess；老式 NAS 常见",
                                    AuthMode::Bearer => "直接带 Authorization: Bearer <token>，少数云服务用",
                                    AuthMode::Cert => "双向 TLS：指定 PEM 证书与私钥，可再加一个私钥口令",
                                };
                                if ui
                                    .selectable_label(current == *mode, mode.label())
                                    .on_hover_text(tip)
                                    .clicked()
                                {
                                    edit.auth = mode.key().to_string();
                                }
                            }
                        });
                });
                ui.add_space(4.0);

                // 账号密码 / 令牌 / 客户端证书，按选中的认证方式切换
                match AuthMode::parse(&edit.auth) {
                    AuthMode::Bearer => {
                        ui.horizontal(|ui| {
                            ui.label("令牌");
                            let lw = label_w(ui, "令牌");
                            let w = (col_w - (lw - l1)).max(120.0);
                            ui.add_sized(
                                [w, row_h],
                                egui::TextEdit::singleline(&mut edit.token)
                                    .password(true)
                                    .hint_text("Bearer token")
                                    .margin(egui::Margin::symmetric(6.0, 4.0)),
                            )
                            .on_hover_text("只存在本机 secrets.bin（DPAPI 加密），不会写进 config.json");
                        });
                    }
                    AuthMode::Cert => {
                        ui.horizontal(|ui| {
                            ui.label("证书文件");
                            let lw = label_w(ui, "证书文件");
                            let w = (col_w - (lw - l1) - 62.0).max(80.0);
                            ui.add_sized(
                                [w, row_h],
                                egui::TextEdit::singleline(&mut edit.cert_path)
                                    .hint_text("PEM（证书 + 私钥）路径")
                                    .margin(egui::Margin::symmetric(6.0, 4.0)),
                            );
                            if ui.add_sized([54.0, row_h], egui::Button::new("浏览")).clicked() {
                                if let Some(p) = rfd::FileDialog::new()
                                    .add_filter("证书 / 私钥", &["pem", "crt", "key", "p12", "pfx"])
                                    .pick_file()
                                {
                                    edit.cert_path = p.to_string_lossy().to_string();
                                }
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label("证书口令");
                            let lw = label_w(ui, "证书口令");
                            let w = (col_w - (lw - l1)).max(120.0);
                            ui.add_sized(
                                [w, row_h],
                                egui::TextEdit::singleline(&mut edit.cert_password)
                                    .password(true)
                                    .hint_text("私钥口令，没有就留空")
                                    .margin(egui::Margin::symmetric(6.0, 4.0)),
                            );
                        });
                    }
                    _ => {
                        ui.horizontal(|ui| {
                            // 这一行的总宽度与上面两行一致：账号输入框左端、密码输入框右端各为边界
                            ui.label("账号");
                            ui.add_sized(
                                [input_w, row_h],
                                egui::TextEdit::singleline(&mut edit.user)
                                    .margin(egui::Margin::symmetric(6.0, 4.0)),
                            );
                            ui.label("密码");
                            ui.add_sized(
                                [input_w, row_h],
                                egui::TextEdit::singleline(&mut edit.password)
                                    .password(true)
                                    .margin(egui::Margin::symmetric(6.0, 4.0)),
                            );
                        });
                    }
                }
                ui.add_space(10.0);

                // 校验提示放在本窗口里，几秒后自动消失
                if let Some((msg, _)) = &self.editor_error {
                    ui.label(egui::RichText::new(msg).color(RED));
                    ui.add_space(6.0);
                }

                // 两个按钮加大并靠右并排，间距收紧
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = egui::vec2(94.0, 32.0);
                        if ui.add(SolidButton::primary("提交", btn)).clicked() {
                            save = true;
                        }
                        if ui.add_sized(btn, egui::Button::new("取消")).clicked() {
                            cancel = true;
                        }
                    });
                });
            });

        if let Some(r) = shown {
            let rect = r.response.rect;
            self.editor_frames = self.editor_frames.saturating_add(1);
            // 第 1 帧的 rect 是按默认尺寸估的、不可信；从第 2 帧起才是真实尺寸，
            // 这时才用「屏幕中心 - 半个窗口」算出精确居中点并钉住。
            if self.editor_pos.is_none() && self.editor_frames >= 2 && screen_ok {
                self.editor_pos = Some(screen.center() - rect.size() / 2.0);
                self.editor_screen = Some(screen.size());
                // 钉住的位置要立刻生效，补一帧重绘
                ctx.request_repaint();
            }
        }

        if cancel {
            self.show_editor = false;
            self.editing = None;
        }
        if save {
            let mut item = self.editing.take().unwrap();
            item.normalize();
            item.webdav_url = normalize_webdav_url(&item.webdav_url);
            item.cache_dir = self.settings.cache_dir.clone();
            if item.webdav_url.trim().is_empty() {
                self.editor_error = Some(("服务器地址不能为空".to_string(), Instant::now()));
                self.editing = Some(item);
            } else if AuthMode::parse(&item.auth) == AuthMode::Cert
                && item.cert_path.trim().is_empty()
            {
                self.editor_error =
                    Some(("选「客户端证书」时得指定 PEM 证书文件".to_string(), Instant::now()));
                self.editing = Some(item);
            } else if AuthMode::parse(&item.auth) == AuthMode::Bearer && item.token.trim().is_empty() {
                self.editor_error = Some(("选「Bearer」时得填令牌".to_string(), Instant::now()));
                self.editing = Some(item);
            } else if self.instances.iter().any(|x| {
                x.id != item.id
                    && !x.auto_drive
                    && !item.auto_drive
                    && x.drive_letter == item.drive_letter
            }) {
                self.editor_error = Some(("该盘符已被其他挂载占用".to_string(), Instant::now()));
                self.editing = Some(item);
            } else {
                // 服务器地址 / 账号 / 认证方式变了，就等于换了个账号：
                // 旧缓存里装的是别人的目录和文件，留着只会让人看到错的内容
                let account_changed = self
                    .instances
                    .iter()
                    .find(|x| x.id == item.id)
                    .map(|old| {
                        old.webdav_url != item.webdav_url
                            || old.user != item.user
                            || old.auth != item.auth
                    })
                    .unwrap_or(false);
                // 列表里可能整条被替换，缓存路径这几个值先留一份
                let cache_dir = item.cache_dir.clone();
                let item_id = item.id.clone();
                let item_name = item.name.clone();
                if self.new_item {
                    self.instances.insert(0, item);
                } else if let Some(pos) = self.instances.iter().position(|x| x.id == item_id) {
                    self.instances[pos] = item;
                }
                save_config(&self.instances);
                if account_changed {
                    clear_caches(&cache_dir, &item_id, &item_name);
                }
                self.editor_error = None;
                self.show_editor = false;
            }
        }
    }
}