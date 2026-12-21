//! 独占全屏顶部悬浮栏状态机测试：验证 2500ms 初始展开、悬停/固定/菜单保活与代次防旧回调。
//!
//! @author kongweiguang

use nndesk_ui::session::fullscreen_hud::{FULLSCREEN_HOVER_LEAVE_GRACE, HoverUpdate};
use nndesk_ui::{FULLSCREEN_INITIAL_REVEAL_DURATION, FullscreenHudState};

/// 只接受首次离栏发出的令牌，测试直接驱动相同回调以确定性验证期限和迟到任务。
fn leave_token(update: HoverUpdate) -> (u64, u64) {
    let HoverUpdate::StartGrace {
        generation,
        leave_generation,
    } = update
    else {
        panic!("预期进入离栏宽限，收到 {update:?}");
    };
    (generation, leave_generation)
}

/// 只有顶部中央标识热区（64×5 外扩 4px，宽 72 高 9）唤出，顶边其余位置不唤出；
/// 离栏宽限内旧回调不能提前结束下一次宽限。
#[test]
fn center_strip_hot_zone_reveals_and_measured_toolbar_retains_hover() {
    use gpui_kit::{Bounds, point, px, size};
    let width = px(1536.5);
    let bar = Bounds::new(point(px(550.), px(0.)), size(px(436.5), px(36.)));
    let mut hud = FullscreenHudState::default();
    let generation = hud.set_active(true);
    hud.on_initial_reveal_timeout(generation);
    hud.set_hide_trigger_strip(true);
    assert_eq!(FULLSCREEN_HOVER_LEAVE_GRACE.as_millis(), 800);
    for x in [732.25, 768.25, 804.] {
        assert_eq!(
            hud.pointer_moved(point(px(x), px(8.9)), width, None, false),
            HoverUpdate::Reveal
        );
        let gap = point(px(if x < 768. { 220. } else { 1200. }), px(5.));
        let first = leave_token(hud.pointer_moved(gap, width, Some(bar), false));
        assert!(hud.is_revealed());
        assert_eq!(
            hud.pointer_moved(gap, width, Some(bar), false),
            HoverUpdate::Unchanged
        );
        assert_eq!(
            hud.pointer_moved(point(px(970.), px(25.)), width, Some(bar), false),
            HoverUpdate::Unchanged
        );
        assert!(!hud.on_hover_leave_timeout(first.0, first.1));
        assert!(hud.is_revealed());
        let second =
            leave_token(hud.pointer_moved(point(px(970.), px(36.)), width, Some(bar), false));
        assert!(!hud.on_hover_leave_timeout(first.0, first.1));
        assert!(hud.is_revealed());
        assert!(hud.on_hover_leave_timeout(second.0, second.1));
        assert!(!hud.is_revealed());
    }
    // 顶边两端、热区外 1px、热区下方均不唤出
    for (x, y) in [
        (0., 1.),
        (1536.25, 1.),
        (731.25, 1.),
        (804.25, 1.),
        (768.25, -0.5),
        (768.25, 9.),
    ] {
        assert_eq!(
            hud.pointer_moved(point(px(x), px(y)), width, None, false),
            HoverUpdate::Unchanged
        );
    }
    assert_eq!(
        hud.pointer_moved(point(px(768.25), px(1.)), width, None, true),
        HoverUpdate::Unchanged
    );
    assert!(!hud.is_revealed());
}

/// 画布点击撤销临时展示和对应回调，其他三个可见性理由仍可独立持有栏体。
#[test]
fn canvas_click_dismisses_only_transient_reveals() {
    use gpui_kit::{point, px};
    let mut hud = FullscreenHudState::default();
    let generation = hud.set_active(true);
    assert!(hud.dismiss_transient_reveal());
    assert!(!hud.is_revealed());
    assert!(!hud.on_initial_reveal_timeout(generation));
    hud.set_hovered(true);
    assert!(!hud.dismiss_transient_reveal());
    let leaving = leave_token(hud.pointer_moved(point(px(20.), px(100.)), px(1200.), None, false));
    assert!(hud.dismiss_transient_reveal());
    assert!(!hud.is_revealed());
    assert!(!hud.on_hover_leave_timeout(leaving.0, leaving.1));
    hud.toggle_pinned();
    assert!(!hud.dismiss_transient_reveal());
    assert!(hud.is_revealed());
    hud.toggle_pinned();
    hud.set_menu_open(true);
    assert!(!hud.dismiss_transient_reveal());
    assert!(hud.is_revealed());
}

/// 顶边触发与真实栏体命中属于不同光标区域，键盘展开后的静止指针也必须根据首次布局归属。
#[test]
fn measured_bar_owns_cursor_only_while_pointer_is_on_visible_bar() {
    use gpui_kit::{Bounds, point, px, size};
    let mut hud = FullscreenHudState::default();
    let width = px(1920.);
    let button = point(px(1050.), px(16.));
    let edge = point(px(5.), px(1.));
    let bar = Some(Bounds::new(
        point(px(760.), px(0.)),
        size(px(400.), px(36.)),
    ));
    hud.set_active(true);
    hud.pointer_moved(button, width, bar, false);
    assert!(hud.is_pointer_over_bar());
    hud.pointer_moved(edge, width, bar, false);
    assert!(!hud.is_pointer_over_bar());
    hud.pointer_moved(button, width, bar, false);
    hud.set_hovered(false);
    assert!(!hud.is_pointer_over_bar());
    hud.pointer_moved(button, width, bar, false);
    assert!(hud.is_pointer_over_bar());
    hud.reset_interaction();
    hud.pointer_moved(button, width, bar, false);
    assert!(!hud.is_pointer_over_bar());
    hud.pointer_moved(edge, width, None, false);
    assert!(!hud.is_pointer_over_bar());
    hud.pointer_moved(button, width, bar, false);
    assert!(hud.is_pointer_over_bar());
    hud.set_active(false);
    assert!(!hud.is_pointer_over_bar());
}

/// 离窗、会话清理与原生全屏退出均同步撤销宽限，过期回调不能影响当前代次。
#[test]
fn leaving_window_reset_and_exit_cancel_grace_immediately() {
    use gpui_kit::{Bounds, point, px, size};
    let mut hud = FullscreenHudState::default();
    let generation = hud.set_active(true);
    hud.on_initial_reveal_timeout(generation);
    let bar = Bounds::new(point(px(300.), px(0.)), size(px(400.), px(36.)));
    let clear_events: [fn(&mut FullscreenHudState); 3] = [
        FullscreenHudState::reset_interaction,
        |hud| {
            hud.set_hovered(false);
        },
        |hud| {
            hud.set_active(false);
        },
    ];
    for clear in clear_events {
        hud.pointer_moved(point(px(310.), px(1.)), px(1000.), Some(bar), false);
        let token =
            leave_token(hud.pointer_moved(point(px(310.), px(37.)), px(1000.), Some(bar), false));
        assert!(hud.is_revealed());
        clear(&mut hud);
        assert!(!hud.is_revealed());
        assert!(!hud.on_hover_leave_timeout(token.0, token.1));
    }
}

/// 失焦和断线会结束一次悬停交互，下一次可通过鼠标唤出，迟到的初次展示回调不可重开旧栏。
#[test]
fn reset_releases_menu_hover_and_pin_without_exiting_native_fullscreen() {
    let mut hud = FullscreenHudState::default();
    let generation = hud.set_active(true);
    hud.set_hide_trigger_strip(true);
    hud.set_hovered(true);
    hud.toggle_pinned();
    hud.set_menu_open(true);
    hud.reset_interaction();
    assert!(hud.is_active());
    assert!(hud.is_trigger_strip_hidden());
    assert!(!hud.is_revealed());
    assert!(!hud.on_initial_reveal_timeout(generation));
    assert!(hud.set_hovered(true));
}

/// 从中央标识快速滑向按钮时，两次移动可能共用收起态的帧；只有新布局可以判定指针是否已经离栏。
#[test]
fn rapid_edge_to_button_move_survives_until_first_expanded_layout() {
    use gpui_kit::{Bounds, point, px, size};
    let mut hud = FullscreenHudState::default();
    let generation = hud.set_active(true);
    let bar = Bounds::new(point(px(300.), px(0.)), size(px(400.), px(36.)));
    let button = point(px(660.), px(19.));
    let width = px(1000.);
    hud.pointer_moved(button, width, Some(bar), false);
    hud.on_initial_reveal_timeout(generation);
    assert!(hud.is_revealed());
    let token = leave_token(hud.pointer_moved(point(px(800.), px(19.)), width, Some(bar), false));
    assert!(hud.on_hover_leave_timeout(token.0, token.1));
    assert_eq!(
        hud.pointer_moved(point(px(500.), px(0.)), width, None, false),
        HoverUpdate::Reveal
    );
    assert_eq!(
        hud.pointer_moved(button, width, None, false),
        HoverUpdate::Unchanged
    );
    assert!(hud.is_revealed());
    assert_eq!(
        hud.pointer_moved(button, width, Some(bar), false),
        HoverUpdate::Unchanged
    );
    let token = leave_token(hud.pointer_moved(point(px(660.), px(50.)), width, Some(bar), false));
    assert!(hud.on_hover_leave_timeout(token.0, token.1));
}

/// 发出原生请求后必须等窗口确认才替换标题栏，否则被系统延迟或拒绝时会呈现错误的退出入口。
#[test]
fn pending_native_toggle_keeps_current_toolbar_until_confirmed() {
    let mut hud = FullscreenHudState::default();
    let now = std::time::Instant::now();
    hud.request_toggle(false, now);
    assert!(!hud.is_active());
}

#[test]
fn entering_fullscreen_reveals_then_hides_on_matching_generation_timeout() {
    assert_eq!(FULLSCREEN_INITIAL_REVEAL_DURATION.as_millis(), 2500);

    let mut hud = FullscreenHudState::default();
    assert!(!hud.is_active());
    assert!(!hud.is_revealed());

    let gen1 = hud.set_active(true);
    assert_eq!(gen1, 1);
    assert!(hud.is_active());
    assert!(hud.is_revealed());

    // 匹配代次触发 2500ms 超时后自动淡出收起
    assert!(hud.on_initial_reveal_timeout(gen1));
    assert!(hud.is_active());
    assert!(!hud.is_revealed());

    // 重复回调保持幂等
    assert!(!hud.on_initial_reveal_timeout(gen1));
}

#[test]
fn stale_generation_timeout_never_hides_newer_fullscreen_session() {
    let mut hud = FullscreenHudState::default();
    let gen1 = hud.set_active(true);
    let gen2 = hud.set_active(false);
    let gen3 = hud.set_active(true);

    assert!(gen1 < gen2 && gen2 < gen3);
    assert!(hud.is_revealed());

    // 迟到的旧代次回调必须被彻底丢弃，不能把新一轮全屏的顶部浮条提前收起
    assert!(!hud.on_initial_reveal_timeout(gen1));
    assert!(!hud.on_initial_reveal_timeout(gen2));
    assert!(hud.is_revealed());

    // 仅当前代次到期才允许收起
    assert!(hud.on_initial_reveal_timeout(gen3));
    assert!(!hud.is_revealed());
}

#[test]
fn hover_pin_and_open_menu_each_keep_fullscreen_hud_revealed() {
    let mut hud = FullscreenHudState::default();
    let generation = hud.set_active(true);
    assert!(hud.on_initial_reveal_timeout(generation));
    assert!(!hud.is_revealed());

    // 鼠标悬停触发常驻，离开后自动收起
    assert!(hud.set_hovered(true));
    assert!(hud.is_revealed());
    assert!(hud.set_hovered(false));
    assert!(!hud.is_revealed());

    // 固定后即使移出鼠标也常驻
    assert!(hud.toggle_pinned());
    assert!(hud.is_revealed());
    assert!(!hud.toggle_pinned());
    assert!(!hud.is_revealed());

    // 控制中心展开期间常驻，关闭后立即收起
    hud.set_menu_open(true);
    assert!(hud.is_revealed());
    hud.set_menu_open(false);
    assert!(!hud.is_revealed());
}

#[test]
fn sync_with_window_fullscreen_reconciles_external_os_transitions() {
    let mut hud = FullscreenHudState::default();

    // 窗口未变时幂等返回 None
    assert_eq!(hud.sync_with_window_fullscreen(false), None);

    // 外部系统快捷键触发进入全屏：自动切换并进入初始展开，返回新代次
    let gen_enter = hud
        .sync_with_window_fullscreen(true)
        .expect("进入全屏应返回新代次");
    assert!(hud.is_active());
    assert!(hud.is_revealed());
    assert_eq!(hud.sync_with_window_fullscreen(true), None);

    // 外部 OS 退出全屏：立即退出全屏 HUD 并递增代次，使旧代次定时器失效
    let gen_exit = hud
        .sync_with_window_fullscreen(false)
        .expect("退出全屏应返回新代次");
    assert!(gen_exit > gen_enter);
    assert!(!hud.is_active());
    assert!(!hud.is_revealed());
    assert!(!hud.on_initial_reveal_timeout(gen_enter));
}

#[test]
fn hide_trigger_strip_hides_collapsed_bar_while_preserving_hover_reveal() {
    let mut hud = FullscreenHudState::default();
    assert!(!hud.is_trigger_strip_hidden());
    assert!(!hud.should_render_trigger_strip());

    let gen1 = hud.set_active(true);
    // 初始展开期不绘制折叠触发条
    assert!(!hud.should_render_trigger_strip());
    assert!(hud.on_initial_reveal_timeout(gen1));
    // 默认收起后显示 4px 顶部细触发条
    assert!(hud.should_render_trigger_strip());

    // 开启「全屏状态隐藏悬浮条」后不再绘制可见细触发条
    assert!(hud.toggle_hide_trigger_strip());
    assert!(hud.is_trigger_strip_hidden());
    assert!(!hud.should_render_trigger_strip());

    // 悬停顶边依然能正常唤出完整悬浮栏
    assert!(hud.set_hovered(true));
    assert!(hud.is_revealed());
    assert!(!hud.should_render_trigger_strip());
    assert!(hud.set_hovered(false));
    assert!(!hud.is_revealed());
    assert!(!hud.should_render_trigger_strip());

    // 退出并重新进入全屏后用户隐藏偏好不丢失
    let _ = hud.set_active(false);
    let gen2 = hud.set_active(true);
    assert!(hud.is_trigger_strip_hidden());
    assert!(hud.on_initial_reveal_timeout(gen2));
    assert!(!hud.should_render_trigger_strip());

    hud.set_hide_trigger_strip(false);
    assert!(hud.should_render_trigger_strip());
}

/// OS 异步期间去重，确认即允许反向操作；若退出被系统拒绝，退出按钮仍在且守卫到期可重试。
#[test]
fn async_fullscreen_toggle_guard_prevents_stale_window_state_flicker() {
    use std::time::{Duration, Instant};

    use nndesk_ui::session::fullscreen_hud::FULLSCREEN_TRANSITION_GUARD_DURATION;

    let mut hud = FullscreenHudState::default();
    let t0 = Instant::now();
    assert!(hud.request_toggle(false, t0));
    assert!(!hud.request_toggle(false, t0 + Duration::from_millis(100)));
    assert_eq!(hud.sync_with_window_fullscreen(false), None);
    assert_eq!(hud.sync_with_window_fullscreen(true), Some(1));
    let t1 = t0 + Duration::from_millis(250);
    assert!(hud.request_toggle(true, t1));
    assert!(hud.is_revealed());
    assert!(!hud.request_toggle(true, t1 + Duration::from_millis(200)));
    assert!(hud.request_toggle(true, t1 + FULLSCREEN_TRANSITION_GUARD_DURATION));
    assert_eq!(hud.sync_with_window_fullscreen(false), Some(2));
    assert!(!hud.is_active());
}
