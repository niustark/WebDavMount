//! 配色、圆角/间距风格、字体加载。


pub(crate) fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for path in [r"C:\Windows\Fonts\simhei.ttf", r"C:\Windows\Fonts\msyh.ttc"] {
        if let Ok(data) = std::fs::read(path) {
            let name = if path.ends_with("simhei.ttf") {
                "simhei"
            } else {
                "msyh"
            };
            fonts
                .font_data
                .insert(name.to_string(), egui::FontData::from_owned(data));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .push(name.to_string());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push(name.to_string());
        }
    }
    ctx.set_fonts(fonts);
}


// ---------- 界面配色：浅灰底 + 白卡片 + 蓝色强调 ----------
/// 窗口/面板底色（浅灰），卡片浮在上面
pub(crate) const UI_BG: egui::Color32 = egui::Color32::from_rgb(0xF1, 0xF3, 0xF5);
/// 卡片、输入框、按钮的底色
pub(crate) const UI_CARD: egui::Color32 = egui::Color32::from_rgb(0xFF, 0xFF, 0xFF);
/// 分隔线与控件描边，比底色略深一点点
pub(crate) const UI_BORDER: egui::Color32 = egui::Color32::from_rgb(0xE3, 0xE6, 0xEB);
/// 主文字：偏冷的深灰，不用纯黑
pub(crate) const UI_TEXT: egui::Color32 = egui::Color32::from_rgb(0x1F, 0x23, 0x29);
/// 次要文字（地址、提示）
pub(crate) const UI_MUTED: egui::Color32 = egui::Color32::from_rgb(0x7A, 0x80, 0x89);
/// 强调蓝：选中项、主按钮、勾选框（与程序图标同一个蓝）
pub(crate) const UI_BLUE: egui::Color32 = egui::Color32::from_rgb(0x2B, 0x6C, 0xF6);
/// 主按钮悬停时稍深一档
pub(crate) const UI_BLUE_DARK: egui::Color32 = egui::Color32::from_rgb(0x1E, 0x5F, 0xE0);
/// 主按钮悬停时浅一档
pub(crate) const UI_BLUE_HOVER: egui::Color32 = egui::Color32::from_rgb(0x4A, 0x83, 0xF8);
/// 悬停描边：比常态深一点的灰（不掺蓝，保持按钮本来就是白底灰边）
pub(crate) const UI_BORDER_DARK: egui::Color32 = egui::Color32::from_rgb(0xD3, 0xD7, 0xDD);
/// 按钮悬停底色（浅灰）
pub(crate) const UI_HOVER_BG: egui::Color32 = egui::Color32::from_rgb(0xF2, 0xF3, 0xF5);
/// 按钮按下底色（再深一档）
pub(crate) const UI_PRESS_BG: egui::Color32 = egui::Color32::from_rgb(0xE8, 0xEA, 0xED);
/// 危险操作的红（删除这类不可逆动作），取自参考按钮 #F56C6C
pub(crate) const UI_DANGER: egui::Color32 = egui::Color32::from_rgb(0xF5, 0x6C, 0x6C);
/// 危险按钮悬停
pub(crate) const UI_DANGER_HOVER: egui::Color32 = egui::Color32::from_rgb(0xF7, 0x89, 0x89);
/// 滚动条手柄的三档灰（滚动条用 bg_fill，按钮用 weak_bg_fill，各管各的）
pub(crate) const UI_SCROLL: egui::Color32 = egui::Color32::from_rgb(0xC9, 0xCF, 0xD8);
pub(crate) const UI_SCROLL_HOVER: egui::Color32 = egui::Color32::from_rgb(0xB4, 0xBB, 0xC6);
pub(crate) const UI_SCROLL_ACTIVE: egui::Color32 = egui::Color32::from_rgb(0xA8, 0xB0, 0xBC);

/// 开关配色，取强调蓝
pub(crate) const SWITCH_BLUE: egui::Color32 = UI_BLUE;

/// 下拉弹层里的「选中项」用不透明主题蓝 + 白字，跟实心按钮是同一个蓝。
/// 全局的 selection.bg_fill 是半透明的（勾选框要透出底色才好看），只在弹层里覆盖。
pub(crate) fn combo_selection_style(ui: &mut egui::Ui) {
    let v = ui.visuals_mut();
    v.selection.bg_fill = UI_BLUE;
    v.selection.stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
}

/// 这套配色对应的 Visuals
pub(crate) fn theme_visuals() -> egui::Visuals {
    let mut v = egui::Visuals::light();

    v.panel_fill = UI_BG;
    v.window_fill = UI_CARD;
    v.extreme_bg_color = UI_CARD; // 输入框、下拉的内部底色
    v.faint_bg_color = egui::Color32::from_rgb(0xFA, 0xFB, 0xFC);
    v.window_stroke = egui::Stroke::new(1.0_f32, UI_BORDER);
    v.window_rounding = egui::Rounding::same(10.0);
    v.menu_rounding = egui::Rounding::same(8.0);
    // 选中文本用半透明蓝；勾选框也用它填色，所以饱和度给足一点
    v.selection.bg_fill = egui::Color32::from_rgba_unmultiplied(0x2B, 0x6C, 0xF6, 0xB4);
    v.selection.stroke = egui::Stroke::new(1.0_f32, UI_BLUE);
    v.hyperlink_color = UI_BLUE;

    // 普通按钮：不填底色，只有一圈 1px 描边，悬停才转浅灰，按下再深一档。
    // bg_fill 和 weak_bg_fill 要分开设：egui 的按钮取 weak_bg_fill，
    // 而滚动条手柄取 bg_fill，所以后者留一支中性灰，不能跟着透明。
    let wv = |bg: egui::Color32,
              weak: egui::Color32,
              border: egui::Color32,
              fg: egui::Color32|
     egui::style::WidgetVisuals {
        bg_fill: bg,
        weak_bg_fill: weak,
        bg_stroke: egui::Stroke::new(1.0_f32, border),
        rounding: egui::Rounding::same(6.0),
        fg_stroke: egui::Stroke::new(1.0_f32, fg),
        // 默认 1.0 会让按钮悬停时撑大一圈，看着抖，这里关掉
        expansion: 0.0,
    };
    v.widgets.noninteractive = wv(UI_BG, UI_BG, UI_BORDER, UI_TEXT);
    v.widgets.inactive = wv(UI_SCROLL, egui::Color32::TRANSPARENT, UI_BORDER, UI_TEXT);
    v.widgets.hovered = wv(UI_SCROLL_HOVER, UI_HOVER_BG, UI_BORDER_DARK, UI_TEXT);
    v.widgets.active = wv(UI_SCROLL_ACTIVE, UI_PRESS_BG, UI_BORDER_DARK, UI_TEXT);
    v.widgets.open = wv(UI_HOVER_BG, UI_HOVER_BG, UI_BORDER_DARK, UI_TEXT);
    v
}

/// 把主题套到并存的全部样式上。
/// 只用 ctx.set_style 会落在「默认样式」上，已经被建好的根 viewport 不认，
/// 所以主窗口第一帧还要再跑一次 all_styles_mut 才能真正生效。
pub(crate) fn apply_theme(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        style.visuals = theme_visuals();
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.window_margin = egui::Margin::same(14.0);
    });
}

