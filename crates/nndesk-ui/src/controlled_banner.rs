//! 本机被远控桌面置顶悬浮提示窗视图（`HostControlledBannerView`）：
//! 当主控制台最小化至托盘或被其他窗口遮挡时，在屏幕顶缘呈现极简可拖拽胶囊提示条：
//! 实时显示控制端设备名、等宽连接计时 `HH:MM:SS`、「详情」展开入口与一键「断开」按钮。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    Context, FontWeight, IntoElement, MouseButton, MouseMoveEvent, Pixels, Point, Render,
    Subscription, Window,
    assets::IconName,
    component::{
        Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
    },
    div,
    prelude::*,
    px, size,
};
use nndesk_application::ports::storage::ThemePreference;

use crate::{
    bridge::{IncomingControllerSession, UiAppBridge},
    theme::{ActiveThemePreferences, ThemeTokens, apply_theme_preference},
    window_drag::{TitlebarInteractiveExt, WindowDragRegion},
};

/// 收起态圆点窗边长（逻辑像素）：默认只显示小圆点，不占屏幕。
pub const BANNER_COLLAPSED_SIZE: f32 = 16.0;
/// 展开态胶囊窗宽度（逻辑像素）。
pub const BANNER_EXPANDED_WIDTH: f32 = 388.0;
/// 展开态胶囊窗高度（逻辑像素）。
pub const BANNER_EXPANDED_HEIGHT: f32 = 44.0;
/// 收起态圆点区分点击展开与拖动移动的位移阈值（逻辑像素）。
pub const BANNER_DRAG_THRESHOLD_PX: f32 = 4.0;
/// 展开态胶囊左端圆点直径（逻辑像素）：与收起态圆点同源同尺寸，
/// 展开/缩回时圆点大小不变，只多出右侧胶囊内容。
pub const BANNER_EXPANDED_DOT_SIZE: f32 = BANNER_COLLAPSED_SIZE;
/// 展开态胶囊水平内边距（逻辑像素）：左端圆点距窗左缘的距离。
pub const BANNER_EXPANDED_PADDING_X: f32 = 12.0;
/// 展开态圆点中心相对收起态圆点中心的偏移：展开只改窗尺寸会让圆点
/// 右移 12px、下移 14px（点开换位置、缩回回原位），切换时须反向移窗抵消。
const BANNER_DOT_CENTER_DELTA_X: f32 =
    BANNER_EXPANDED_PADDING_X + BANNER_EXPANDED_DOT_SIZE / 2.0 - BANNER_COLLAPSED_SIZE / 2.0;
const BANNER_DOT_CENTER_DELTA_Y: f32 = BANNER_EXPANDED_HEIGHT / 2.0 - BANNER_COLLAPSED_SIZE / 2.0;

/// 计算展开/缩回切换后的目标窗原点：以圆点中心为锚点，展开胶囊左端
/// 圆点与收起圆点同位置。`expanded` 为切换后的状态。
pub fn banner_toggle_origin(origin: Point<Pixels>, expanded: bool) -> (f32, f32) {
    let (x, y) = (origin.x.as_f32(), origin.y.as_f32());
    if expanded {
        (x - BANNER_DOT_CENTER_DELTA_X, y - BANNER_DOT_CENTER_DELTA_Y)
    } else {
        (x + BANNER_DOT_CENTER_DELTA_X, y + BANNER_DOT_CENTER_DELTA_Y)
    }
}

/// 把当前窗原点归一为收起态圆点窗原点（位置落盘用）：展开态保存时
/// 若直接存胶囊原点，下次被控收起圆点会偏到胶囊左上角。
pub fn banner_collapsed_origin(origin: Point<Pixels>, expanded: bool) -> (f32, f32) {
    if expanded {
        banner_toggle_origin(origin, false)
    } else {
        (origin.x.as_f32(), origin.y.as_f32())
    }
}

/// 收起态圆点一次按下周期：记录按下点与当时窗原点，拖动后按总位移算目标原点。
#[derive(Clone, Copy)]
struct BannerPress {
    origin_local: Point<Pixels>,
    window_origin: Point<Pixels>,
    dragged: bool,
}

/// 计算收起态拖动目标窗原点：总位移未超阈值返回 `None`（仍算点击），
/// 超过则返回按下时窗原点加总位移。当前屏幕坐标用当前窗原点加事件局部坐标，
/// 窗口已被手动移动后公式仍成立，不会累积漂移。
pub fn banner_drag_target(
    origin_local: Point<Pixels>,
    press_window_origin: Point<Pixels>,
    current_local: Point<Pixels>,
    current_window_origin: Point<Pixels>,
) -> Option<(f32, f32)> {
    let dx = (current_window_origin.x + current_local.x - press_window_origin.x - origin_local.x)
        .as_f32();
    let dy = (current_window_origin.y + current_local.y - press_window_origin.y - origin_local.y)
        .as_f32();
    if dx.hypot(dy) <= BANNER_DRAG_THRESHOLD_PX {
        None
    } else {
        Some((
            press_window_origin.x.as_f32() + dx,
            press_window_origin.y.as_f32() + dy,
        ))
    }
}

/// 格式化秒数为 `HH:MM:SS` 等宽时长文本。
pub fn format_duration_hms(total_secs: u64) -> String {
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

/// 移窗回调：`(x, y, size)`，`size` 为 `Some` 时桌面层原子改位置+尺寸
/// （展开/缩回锚定圆点中心），`None` 时只移动（圆点拖动）。
pub type BannerMoveWindowCallback = Arc<dyn Fn(f32, f32, Option<(f32, f32)>) + Send + Sync>;

/// 桌面置顶防捕获「本机被控中」悬浮胶囊窗根视图。
pub struct HostControlledBannerView {
    bridge: Arc<dyn UiAppBridge>,
    on_expand_console: Arc<dyn Fn() + Send + Sync>,
    on_layout_changed: Arc<dyn Fn() + Send + Sync>,
    on_move_window: BannerMoveWindowCallback,
    press: Option<BannerPress>,
    controllers: Vec<IncomingControllerSession>,
    expanded: bool,
    theme_prefs: ActiveThemePreferences,
    _appearance_sub: Subscription,
}

impl HostControlledBannerView {
    /// 创建桌面被控悬浮提示视图并绑定系统主题外观变更订阅。
    pub fn new(
        bridge: Arc<dyn UiAppBridge>,
        on_expand_console: Arc<dyn Fn() + Send + Sync>,
        on_layout_changed: Arc<dyn Fn() + Send + Sync>,
        on_move_window: BannerMoveWindowCallback,
        theme_prefs: ActiveThemePreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        apply_theme_preference(
            theme_prefs.preference,
            theme_prefs.reduce_motion,
            window.appearance(),
            cx,
        );
        let controllers = bridge.incoming_controllers();
        let appearance_sub = cx.observe_window_appearance(window, |view, window, cx| {
            if view.theme_prefs.preference == ThemePreference::System {
                apply_theme_preference(
                    ThemePreference::System,
                    view.theme_prefs.reduce_motion,
                    window.appearance(),
                    cx,
                );
                cx.notify();
            }
        });
        Self {
            bridge,
            on_expand_console,
            on_layout_changed,
            on_move_window,
            press: None,
            controllers,
            expanded: false,
            theme_prefs,
            _appearance_sub: appearance_sub,
        }
    }

    /// 当前是否展开态（桌面层落盘位置时归一为收起圆点原点用）。
    pub fn is_expanded(&self) -> bool {
        self.expanded
    }

    /// 切换圆点/详情展开态：以圆点中心为锚点同步移窗+改尺寸，
    /// 展开胶囊左端圆点与收起圆点同大小同位置，不跳动。此处坐标均为
    /// 客户区逻辑坐标；桌面层先原子改位置+尺寸（Windows 一次
    /// `SetWindowPos`，并按实测非客户区内缩/边框与当前 DPI 换算为
    /// 窗口矩形，否则客户区落点偏移一个左边框内缩量且往返累积漂移），
    /// 再 `resize` 兜底非 Windows 平台（移窗为空操作时至少尺寸生效）。
    fn toggle_expanded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.expanded = !self.expanded;
        let (width, height) = if self.expanded {
            (BANNER_EXPANDED_WIDTH, BANNER_EXPANDED_HEIGHT)
        } else {
            (BANNER_COLLAPSED_SIZE, BANNER_COLLAPSED_SIZE)
        };
        let (x, y) = banner_toggle_origin(window.bounds().origin, self.expanded);
        (self.on_move_window)(x, y, Some((width, height)));
        // Windows 同步 SetWindowPos 在点击派发栈内重入 WM_SIZE/WM_MOVE，
        // GPUI 的 resize 回调此时更新窗口失败（App 已借用），viewport_size
        // 停留在旧尺寸：展开后仍按 16px 视口布局，圆点被裁得只剩一点点
        // 且位置对不齐；随后 resize 同尺寸不再触发 WM_SIZE，永远不自愈。
        // 手动 bounds_changed 从平台层重读 content_size 同步视口并重绘
        // （同时清理透明区域的重绘残留）。
        window.bounds_changed(cx);
        window.resize(size(px(width), px(height)));
        // 通知桌面层同步悬浮窗状态（置顶/防录屏属性刷新）。
        (self.on_layout_changed)();
        cx.notify();
    }

    /// 刷新当前入站被控会话快照并重绘计时器。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.controllers = self.bridge.incoming_controllers();
        cx.notify();
    }

    /// 同步主控制台广播的主题变更。
    pub fn apply_theme(
        &mut self,
        preference: ThemePreference,
        reduce_motion: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.theme_prefs = ActiveThemePreferences {
            preference,
            reduce_motion,
        };
        apply_theme_preference(preference, reduce_motion, window.appearance(), cx);
        cx.notify();
    }
}

impl Render for HostControlledBannerView {
    /// 渲染被控胶囊摘要与操作按钮：整条胶囊作为外层 `WindowDragRegion` 并禁用双击缩放，
    /// 摘要、左右边距、按钮间隙与盾牌图标像素均可拖；「详情」「断开」两个 `Button` 各自
    /// `.titlebar_interactive()` 仅遮挡自身精确命中框，既保留点击又避免按钮间隙形成拖动死区。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeTokens::current(window, cx);
        let count = self.controllers.len();
        let longest_secs = self
            .controllers
            .iter()
            .map(|item| item.connected_secs)
            .max()
            .unwrap_or(0);
        let summary = match self.controllers.first() {
            Some(first) if count > 1 => format!("{} 等 {count} 台正在远控", first.client_name),
            Some(first) => format!("正在被 {} 远控", first.client_name),
            None => "本机远控已结束".to_owned(),
        };
        let expand_cb = Arc::clone(&self.on_expand_console);

        if !self.expanded {
            // 收起态：窗口即 16px 圆点本身，热区与视觉一致，不超出圆点。
            // 不走 WindowDragRegion：Windows 原生 Drag 命中区会吞掉点击，
            // 圆点无法既拖动又点击展开。改自建按下/移动/抬起状态机：
            // 位移超阈值才拖动（macOS/Linux 交系统移动，Windows 由桌面层
            // SetWindowPos 手动移窗），未超阈值抬起才展开。
            return div()
                .id("host-controlled-banner-dot")
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|view, event: &gpui_kit::MouseDownEvent, window, _| {
                        view.press = Some(BannerPress {
                            origin_local: event.position,
                            window_origin: window.bounds().origin,
                            dragged: false,
                        });
                    }),
                )
                .on_mouse_move(cx.listener(|view, event: &MouseMoveEvent, window, _| {
                    if event.pressed_button != Some(MouseButton::Left) {
                        view.press = None;
                        return;
                    }
                    let Some(press) = view.press else { return };
                    let Some((x, y)) = banner_drag_target(
                        press.origin_local,
                        press.window_origin,
                        event.position,
                        window.bounds().origin,
                    ) else {
                        return;
                    };
                    if !press.dragged {
                        if let Some(press) = view.press.as_mut() {
                            press.dragged = true;
                        }
                        // macOS/Linux 系统接管移动；Windows 为空操作，
                        // 靠下面的桌面层回调手动移窗。
                        window.start_window_move();
                    }
                    (view.on_move_window)(x, y, None);
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|view, _, window, cx| {
                        let dragged = view.press.take().is_some_and(|press| press.dragged);
                        if !dragged {
                            view.toggle_expanded(window, cx);
                        }
                    }),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|view, _, _, _| {
                        view.press = None;
                    }),
                )
                .child(
                    div()
                        .w(px(BANNER_COLLAPSED_SIZE))
                        .h(px(BANNER_COLLAPSED_SIZE))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(gpui_kit::rgb(0x22c55e)),
                )
                .into_any_element();
        }

        WindowDragRegion::new("nndesk-host-controlled-banner")
            .allow_double_click(false)
            .size_full()
            .px(px(BANNER_EXPANDED_PADDING_X))
            .bg(theme.popup_surface)
            .rounded_full()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .id("host-controlled-banner-drag")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pr(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("host-controlled-banner-dot-expanded")
                            .w(px(BANNER_EXPANDED_DOT_SIZE))
                            .h(px(BANNER_EXPANDED_DOT_SIZE))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(gpui_kit::rgb(0x22c55e))
                            .cursor_pointer()
                            .titlebar_interactive()
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.toggle_expanded(window, cx);
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(theme.text_xs)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(summary),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(theme.text_xs)
                            .text_color(theme.accent)
                            .child(format_duration_hms(longest_secs)),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        Button::new("host-banner-expand")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Maximize2)
                            .label("详情")
                            .titlebar_interactive()
                            .on_click(cx.listener(move |_, _, _, _| {
                                (expand_cb)();
                            })),
                    )
                    .child(
                        Button::new("host-banner-disconnect")
                            .danger()
                            .xsmall()
                            .label("断开")
                            .titlebar_interactive()
                            .on_click(cx.listener(|view, _, _, cx| {
                                let _ = view.bridge.disconnect_all_incoming_controllers();
                                view.controllers = view.bridge.incoming_controllers();
                                cx.notify();
                            })),
                    )
                    .child(
                        Icon::new(IconName::Shield)
                            .size(px(13.0))
                            .text_color(theme.accent),
                    ),
            )
            .into_any_element()
    }
}
