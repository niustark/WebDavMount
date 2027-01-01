//! 主窗口：标题栏、挂载卡片列表、底部操作条、更新提示。

use crate::App;
use std::path::Path;
use std::time::{Duration, Instant};
use crate::trim_memory;
use crate::config::{save_config, save_settings, MountInstance};
use crate::cred;
use crate::fs::clear_caches;
use crate::update;
use crate::{autostart_enabled, set_autostart};
use crate::tray;
use crate::{LANZOU_CODE, LANZOU_PAGE, RED, UpdateState};
use crate::util::human_bytes;
use super::theme::*;
use super::widgets::*;

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 主题必须在主窗口第一帧再套一遍：启动时在 creator 里设的样式只落到默认样式上，
        // 已被建好的根 viewport 不认，会出现「按钮还是系统默认灰」的现象。
        if !self.themed {
            self.themed = true;
            apply_theme(ctx);
        }

        // 首次显示时把窗口摆到桌面正中；刚启动那一两帧还拿不到显示器尺寸。
        // 注意：窗口按设置「启动后隐藏」时 egui 永远拿不到显示器尺寸，
        // 所以试到第 20 帧就放弃，不能一直 request_repaint（否则界面线程空转 100% CPU）。
        if !self.centered {
            if let Some(cmd) = egui::ViewportCommand::center_on_screen(ctx) {
                ctx.send_viewport_cmd(cmd);
                self.centered = true;
            } else if self.startup_frames > 20 {
                self.centered = true;
            } else {
                ctx.request_repaint();
            }
        }

        // 按设置决定启动后是否只留在托盘里。等窗口真正建好再隐藏，避免首帧指令被丢掉
        self.startup_frames = self.startup_frames.saturating_add(1);
        if self.startup_frames == 3 && self.settings.start_hidden && tray::icon_ok() {
            tray::log("按设置启动后隐藏窗口");
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        // 点窗口的 × 只是收进托盘，程序继续在后台挂载；
        // 只有托盘菜单里的「退出」才真正结束进程。
        if tray::quit_requested() {
            tray::log("收到退出请求，先卸载所有挂载再退出");
            // 托盘那边 5 秒后会强杀进程兜底，所以清理必须抢在前面做完
            self.unmount_all();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if ctx.input(|i| i.viewport().close_requested()) {
            if tray::icon_ok() {
                tray::log("点 × 收进托盘");
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                // egui 的隐藏命令偶尔不生效（窗口还在原地），再用 Win32 兜一层
                tray::hide_main_window();
            } else {
                // 托盘图标没建起来时不让窗口消失，否则就再也点不回来了
                tray::log("点 × 但托盘图标不可用，直接退出");
            }
        }

        // 主窗口里点右键 = 直接退出程序（关表单、开着关于窗口时不触发）
        if !self.show_editor && !self.show_about {
            let right_clicked = ctx.input(|i| i.pointer.secondary_clicked());
            if right_clicked {
                let inside = ctx
                    .input(|i| i.pointer.interact_pos())
                    .is_some_and(|p| ctx.screen_rect().contains(p));
                if inside {
                    tray::log("主窗口点右键，直接退出");
                    tray::request_quit();
                }
            }
        }

        // 启动约 10 秒后查一次新版本：只查一次，失败静默，不写任何文件
        if !self.auto_checked && self.started_at.elapsed() >= Duration::from_secs(10) {
            self.auto_checked = true;
            if self.settings.auto_check_update && !self.settings.update_manifest_url.trim().is_empty() {
                let manifest = self.settings.update_manifest_url.clone();
                let page = if self.settings.update_page_url.trim().is_empty() {
                    LANZOU_PAGE.to_string()
                } else {
                    self.settings.update_page_url.clone()
                };
                let shared = self.update_shared.clone();
                let repaint_ctx = ctx.clone();
                std::thread::spawn(move || {
                    if let Ok(mut state) = shared.lock() {
                        *state = UpdateState::Checking;
                    }
                    // 主源连不上时自动换镜像，避免国内网络下永远查不到新版本
                    let candidates = [manifest.as_str(), update::MANIFEST_MIRROR];
                    let result = update::check_any(&candidates, &page);
                    // 失败只写日志，界面上不弹任何提示：没网/镜像抽风都很正常，
                    // 挂在那里一条黄条只会让人以为程序坏了
                    if let Err(e) = &result {
                        tray::log(&format!("检查更新失败（已忽略）: {e}"));
                    }
                    if let Ok(mut state) = shared.lock() {
                        *state = match result {
                            Ok(Some(info)) => UpdateState::Available(info),
                            Ok(None) => UpdateState::UpToDate,
                            Err(_) => UpdateState::Idle,
                        };
                    }
                    repaint_ctx.request_repaint();
                });
            }
        }

        let mut actions: Vec<(String, &'static str)> = Vec::new();

        egui::CentralPanel::default().show(ctx, |ui| {
            // 竖向挨紧：默认每两个控件之间塞 8，这里收到 4，
            // 分隔线上下一共能省掉二十来个像素
            ui.spacing_mut().item_spacing.y = 4.0;
            // 第一行：整行从右往左排——最右菜单按钮，「更改」紧贴在它左边（间距走
            // item_spacing.x = 8，跟卡片里按钮之间的距离完全一致），缓存路径框吃满
            // 剩下的宽度，最左才是「新增挂载」
            ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.hamburger.is_none() {
                        self.hamburger = Some(hamburger_texture(ui.ctx()));
                    }
                    let icon = self.hamburger.as_ref().unwrap().clone();
                    let button = egui::Button::image(
                        egui::Image::new((icon.id(), egui::vec2(20.0, 20.0))),
                    )
                    .frame(true)
                    .rounding(5.0)
                    // 图标 20 + 上下 padding 6+6 = 32，跟「新增挂载」「更改」齐平
                    .min_size(egui::vec2(34.0, 32.0));
                    let resp = ui.add(button);
                    if resp.clicked() {
                        self.menu_open = !self.menu_open;
                    }
                    if self.menu_open {
                        // 自己摆位置：弹层右边缘跟按钮右边缘对齐
                        const MENU_W: f32 = 172.0;
                        let pos = egui::pos2(
                            resp.rect.right() - MENU_W,
                            resp.rect.bottom() + 4.0,
                        );
                        let area = egui::Area::new(egui::Id::new("toolbar_menu"))
                            .order(egui::Order::Foreground)
                            .fixed_pos(pos)
                            .show(ui.ctx(), |ui| {
                                egui::Frame::popup(ui.style()).show(ui, |ui| {
                                    ui.set_width(MENU_W);
                                    if toggle_row(ui, "开机启动", &mut self.autostart) {
                                        set_autostart(self.autostart);
                                        self.autostart = autostart_enabled();
                                    }
                                    ui.add_space(4.0);
                                    if toggle_row(
                                        ui,
                                        "启动后隐藏窗口",
                                        &mut self.settings.start_hidden,
                                    ) {
                                        save_settings(&self.settings);
                                    }
                                });
                            });
                        // 点别处或按 Esc 收起
                        let menu_rect = area.response.rect;
                        let ctx = ui.ctx().clone();
                        let clicked_out = ctx.input(|i| i.pointer.any_click())
                            && ctx.input(|i| i.pointer.interact_pos()).is_some_and(|p| {
                                !menu_rect.contains(p) && !resp.rect.contains(p)
                            });
                        if clicked_out || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                            self.menu_open = false;
                        }
                    }

                // 「更改」：紧挨菜单按钮，中间只有 8 的 item_spacing
                if ui
                    .add_sized(
                        [56.0, 32.0],
                        egui::Button::new(egui::RichText::new("更改").size(16.0)),
                    )
                    .clicked()
                {
                    let mut dialog = rfd::FileDialog::new();
                    if Path::new(&self.settings.cache_dir).is_dir() {
                        dialog = dialog.set_directory(&self.settings.cache_dir);
                    }
                    if let Some(dir) = dialog.pick_folder() {
                        self.settings.cache_dir = dir.to_string_lossy().into_owned();
                    }
                }

                // 缓存路径框：把中间剩下的宽度全吃掉，别留一大片空白
                // （预留标签 ~60、新增挂载 96，再留两条 8 的间距）
                let edit_w = (ui.available_width() - 60.0 - 96.0 - 16.0).max(140.0);
                ui.add_sized(
                    [edit_w, 26.0],
                    egui::TextEdit::singleline(&mut self.settings.cache_dir)
                        .margin(egui::Margin::symmetric(5.0, 4.0)),
                );
                ui.label(egui::RichText::new("缓存路径").color(UI_MUTED));

                if ui
                    .add(SolidButton::primary("新增挂载", egui::vec2(96.0, 32.0)))
                    .clicked()
                {
                    actions.push((String::new(), "new"));
                }
            });
            });

            // 有新版本时在最上面挂一条提示：点它直接打开下载页，提取码直接写在提示里
            let available = match self.update_shared.lock() {
                Ok(state) => match &*state {
                    UpdateState::Available(info) => Some(info.clone()),
                    _ => None,
                },
                Err(_) => None,
            };
            if let Some(info) = available {
                let text = format!(
                    "发现新版本 v{} · 点击下载（蓝奏云提取码 {}）",
                    info.version, LANZOU_CODE
                );
                egui::Frame::none()
                    .fill(egui::Color32::from_rgb(0xFF, 0xF4, 0xF4))
                    .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(0xF3, 0xC9, 0xC9)))
                    .rounding(6.0)
                    .inner_margin(egui::Margin::symmetric(10.0, 7.0))
                    .show(ui, |ui| {
                        let resp = ui.add(
                            egui::Label::new(
                                egui::RichText::new(text)
                                    .size(15.0)
                                    .color(egui::Color32::from_rgb(178, 34, 34)),
                            )
                            .sense(egui::Sense::click()),
                        );
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        let resp = if info.notes.trim().is_empty() {
                            resp
                        } else {
                            resp.on_hover_text(&info.notes)
                        };
                        if resp.clicked() {
                            let _ = update::open_url(&info.url);
                        }
                    });
                ui.add_space(6.0);
            }


            // 上传任务区：有上传才出现，显示进度条 / 速度 / 剩余时间
            let uploads = crate::upload::global().snapshot();
            if !uploads.is_empty() {
                ui.add_space(2.0);
                for task in &uploads {
                    let frac = if task.total == 0 {
                        0.0
                    } else {
                        (task.sent as f64 / task.total as f64) as f32
                    };
                    let (title_color, status_text) = match task.status {
                        crate::upload::Status::Running => (
                            egui::Color32::from_rgb(0x25, 0x63, 0xEB),
                            format!(
                                "{} / {}  ·  {}/s  ·  剩余 {}",
                                human_bytes(task.sent),
                                human_bytes(task.total),
                                human_bytes(task.speed as u64),
                                match task.eta_secs {
                                    Some(s) if s < 3600 => format!("{}秒", s),
                                    Some(s) => format!("{}分{}秒", s / 60, s % 60),
                                    None => "计算中".to_string(),
                                }
                            ),
                        ),
                        crate::upload::Status::Done => (
                            egui::Color32::from_rgb(0x12, 0xA1, 0x50),
                            format!("已完成 · {}", human_bytes(task.total)),
                        ),
                        crate::upload::Status::Failed => (
                            RED,
                            format!("上传失败：{}", task.error),
                        ),
                    };
                    egui::Frame::none()
                        .fill(egui::Color32::from_rgb(0xF8, 0xFA, 0xFC))
                        .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(0xE2, 0xE8, 0xF0)))
                        .rounding(6.0)
                        .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(&task.name)
                                        .size(14.0)
                                        .strong()
                                        .color(title_color),
                                );
                                ui.label(
                                    egui::RichText::new(format!("→ {}", task.mount))
                                        .size(12.0)
                                        .color(UI_MUTED),
                                );
                            });
                            let bar = egui::ProgressBar::new(frac)
                                .show_percentage()
                                .desired_height(10.0);
                            ui.add(bar);
                            ui.label(egui::RichText::new(&status_text).size(12.0).color(UI_MUTED));
                        });
                    ui.add_space(3.0);
                }
            }

            ui.separator();

            // 全局状态行已去掉，失败提示只在对应卡片 / 设置窗里短暂出现
            self.tick_messages(ctx);

            // 挂载条目多了以后用滚动条，避免撑出窗口
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
            // 卡片之间挨紧一点，不然一屏看不到几张
            ui.spacing_mut().item_spacing.y = 5.0;
            if self.instances.is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space(60.0);
                    ui.label("还没有挂载配置，点击下方「新增挂载」开始");
                });
            }

            for inst in self.instances.clone() {
                let running = self.running.get(&inst.id);
                card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.strong(&inst.name);
                        if running.is_some() {
                            ui.label(egui::RichText::new("已挂载").color(egui::Color32::from_rgb(0x12, 0xA1, 0x50)));
                        } else {
                            ui.label(egui::RichText::new("未挂载").color(UI_MUTED));
                        }
                        ui.add_space(10.0);
                        // 盘符跟在挂载状态后面，一眼看到挂的是哪个盘
                        if let Some(mounted) = running {
                            ui.label(egui::RichText::new(format!("本地盘符: {}:", mounted.drive)).color(UI_MUTED));
                        } else {
                            // 自动选择时直接显示会拿到哪个盘符，避免只写「自动选择」看不出结果
                            let preview = self.auto_drive_preview();
                            ui.label(
                                egui::RichText::new(format!(
                                    "本地盘符: {}",
                                    if inst.auto_drive {
                                        match preview {
                                            Some(c) => format!("自动选择（{}:）", c),
                                            None => "自动选择（无可用盘符）".to_string(),
                                        }
                                    } else {
                                        format!("{}:", inst.drive_letter)
                                    }
                                ))
                                .color(UI_MUTED),
                            );
                        }
                    });

                    // 服务器地址
                    ui.label(egui::RichText::new(&inst.webdav_url).color(UI_MUTED));

                    // 这个条目自己的失败提示，几秒后自动消失
                    if let Some((msg, _)) = self.card_errors.get(&inst.id) {
                        ui.label(egui::RichText::new(msg).color(RED));
                    }

                    ui.horizontal(|ui| {
                        let sz = egui::vec2(64.0, 30.0);
                        if running.is_some() {
                            if ui.add_sized(sz, egui::Button::new("打开")).clicked() {
                                actions.push((inst.id.clone(), "open"));
                            }
                            if ui.add_sized(sz, egui::Button::new("卸载")).clicked() {
                                actions.push((inst.id.clone(), "unmount"));
                            }
                        } else if ui.add_sized(sz, egui::Button::new("挂载")).clicked() {
                            actions.push((inst.id.clone(), "mount"));
                        }
                        // 编辑放前面，清缓存压到删除旁边：编辑是高频操作，
                        // 清缓存属于偶尔修一次目录显示
                        if ui.add_sized(sz, egui::Button::new("编辑")).clicked() {
                            actions.push((inst.id.clone(), "edit"));
                        }
                        if ui
                            .add_sized(sz, egui::Button::new("清缓存"))
                            .on_hover_text("清空这个挂载的目录列表与文件缓存，重新进入目录时会重新拉取")
                            .clicked()
                        {
                            actions.push((inst.id.clone(), "clear_cache"));
                        }
                        if ui.add(SolidButton::danger("删除", sz)).clicked() {
                            actions.push((inst.id.clone(), "delete"));
                        }
                    });
                });
                ui.add_space(6.0);
            }
                });
        });

        for (id, op) in actions {
            match op {
                "mount" => {
                    if let Some(inst) = self.instance(&id).cloned() {
                        self.mount(&inst);
                    }
                }
                "unmount" => self.unmount(&id),
                "clear_cache" => {
                    if let Some(inst) = self.instance(&id).cloned() {
                        clear_caches(&inst.cache_dir, &id, &inst.name);
                        tray::notify(
                            "缓存已清空",
                            &format!("「{}」的目录列表与文件缓存已清空", inst.name),
                            false,
                        );
                    }
                }
                "open" => {
                    if let Some(mounted) = self.running.get(&id) {
                        let _ = std::process::Command::new("explorer.exe")
                            .arg(format!("{}:\\", mounted.drive))
                            .spawn();
                    }
                }
                "edit" => {
                    self.editing = self.instance(&id).cloned();
                    self.new_item = false;
                    self.show_editor = true;
                    self.editor_frames = 0;
                    self.editor_pos = None;
                    self.editor_error = None;
                }
                "delete" => {
                    self.unmount(&id);
                    self.instances.retain(|x| x.id != id);
                    // 配置删掉了，DPAPI 里的密码也要跟着删，别留下解密得出来的残渣
                    cred::remove(&id);
                    save_config(&self.instances);
                }
                "new" => {
                    self.editing = Some(MountInstance::default());
                    self.new_item = true;
                    self.show_editor = true;
                    self.editor_frames = 0;
                    self.editor_pos = None;
                    self.editor_error = None;
                }
                _ => {}
            }
        }

        // 每两分钟把闲置的内存还给系统，避免任务管理器里长期显示几百 MB
        if self.last_trim.elapsed() > Duration::from_secs(120) {
            trim_memory();
            self.last_trim = Instant::now();
        }

        self.editor_ui(ctx);

        // 托盘右键「关于」：托盘线程只置标记，这里开窗
        if tray::about_requested() {
            self.show_about = true;
        }
        self.about_ui(ctx);

        // 有上传在跑时按 250ms 刷新，进度条和速度才跟得上；否则回到 500ms 省电
        let repaint_ms = if crate::upload::global().has_running() { 250 } else { 500 };
        ctx.request_repaint_after(Duration::from_millis(repaint_ms));
    }
}

