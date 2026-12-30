//! 异步开窗令牌防 ABA 竞态与滚轮系统倍率短时 TTL 缓存单元测试。
//!
//! @author kongweiguang

use std::{
    cell::Cell,
    time::{Duration, Instant},
};

use nndesk_domain::SessionId;
use nndesk_ui::WheelSystemScrollScale;

use super::WindowRegistry;
use crate::session_bridge::{WHEEL_SCROLL_SCALE_CACHE_TTL, WheelScrollScaleCache};

/// 验证主/副屏异步开窗令牌在「打开 → 取消 → 重开」ABA 序列下绝不被旧任务误拔新令牌。
#[test]
fn session_open_tokens_prevent_aba_clobber_and_deduplicate_inflight_opens() {
    let mut reg = WindowRegistry::default();
    let sid = SessionId::new();

    let token1 = reg.begin_session_open(sid).expect("首次主窗开窗应获得令牌");
    assert_eq!(
        reg.begin_session_open(sid),
        None,
        "同会话主窗在途时重复触发应被去重"
    );

    reg.cancel_session_open(sid);
    let token2 = reg
        .begin_session_open(sid)
        .expect("取消后重新开窗应获得新的单调令牌");
    assert_ne!(token1, token2);

    assert!(
        !reg.finish_session_open(sid, token1),
        "已取消的旧开窗任务回包必须被拒绝，且不能破坏新任务令牌"
    );
    assert!(
        reg.finish_session_open(sid, token2),
        "新开窗任务回包必须保持有效并成功消费"
    );
    assert!(
        !reg.finish_session_open(sid, token2),
        "同一令牌不可重复消费"
    );

    // 副屏同样具备严格令牌去重与防 ABA 语义。
    let sec1 = reg
        .begin_secondary_session_open(sid, 1)
        .expect("首次副屏开窗应获得令牌");
    assert_eq!(reg.begin_secondary_session_open(sid, 1), None);
    reg.cancel_secondary_session_open(sid, 1);
    let sec2 = reg
        .begin_secondary_session_open(sid, 1)
        .expect("取消后重新拆出同副屏应获得新令牌");
    assert_ne!(sec1, sec2);
    assert!(!reg.finish_secondary_session_open(sid, 1, sec1));
    assert!(reg.finish_secondary_session_open(sid, 1, sec2));
}

/// 验证主会话销毁时同步撤销其全部在途副屏开窗令牌，且不影响其他活跃会话。
#[test]
fn cancel_secondary_opens_for_session_only_cancels_target_session() {
    let mut reg = WindowRegistry::default();
    let sid_a = SessionId::new();
    let sid_b = SessionId::new();

    let a_d1 = reg.begin_secondary_session_open(sid_a, 1).unwrap();
    let a_d2 = reg.begin_secondary_session_open(sid_a, 2).unwrap();
    let b_d1 = reg.begin_secondary_session_open(sid_b, 1).unwrap();

    reg.cancel_secondary_opens_for_session(sid_a);

    assert!(!reg.finish_secondary_session_open(sid_a, 1, a_d1));
    assert!(!reg.finish_secondary_session_open(sid_a, 2, a_d2));
    assert!(
        reg.finish_secondary_session_open(sid_b, 1, b_d1),
        "其他会话的在途副屏开窗不得被误取消"
    );
}

/// 验证滚轮倍率缓存在 250ms TTL 内复用缓存（零重复系统查询），到期后立即刷新感知最新 SPI 变更。
#[test]
fn wheel_scroll_scale_cache_reuses_within_ttl_and_refreshes_after_expiry() {
    let mut cache = WheelScrollScaleCache::new();
    let t0 = Instant::now();
    let queries = Cell::new(0usize);

    let mut read_at = |offset: Duration, simulated_lines: u32| {
        cache.get_or_refresh(t0 + offset, || {
            queries.set(queries.get() + 1);
            WheelSystemScrollScale::from_windows_spi(Some(simulated_lines), Some(3))
        })
    };

    // 首次读取触发一次 OS 查询。
    assert_eq!(
        read_at(Duration::ZERO, 3),
        WheelSystemScrollScale::from_windows_spi(Some(3), Some(3))
    );
    assert_eq!(queries.get(), 1);

    // 连续高速滚动（TTL 之内）完全命中缓存，绝不重复触发 OS 查询。
    for ms in [8u64, 16, 60, 120, 249] {
        assert_eq!(
            read_at(Duration::from_millis(ms), 99),
            WheelSystemScrollScale::from_windows_spi(Some(3), Some(3))
        );
    }
    assert_eq!(queries.get(), 1);

    // 达到 TTL 后立即刷新并捕捉运行期 SPI 变化（含 WHEEL_PAGESCROLL = u32::MAX 与禁用 0）。
    assert_eq!(
        read_at(WHEEL_SCROLL_SCALE_CACHE_TTL, u32::MAX),
        WheelSystemScrollScale::from_windows_spi(Some(u32::MAX), Some(3))
    );
    assert_eq!(queries.get(), 2);

    assert_eq!(
        read_at(WHEEL_SCROLL_SCALE_CACHE_TTL * 2, 0),
        WheelSystemScrollScale::from_windows_spi(Some(0), Some(3))
    );
    assert_eq!(queries.get(), 3);
}
