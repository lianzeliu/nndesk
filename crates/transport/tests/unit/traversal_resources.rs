//! 资源档案、套接字配额和释放路径回归。
//! @author kongweiguang

use super::*;

/// 在隔离测试池中读取分类计数，不向生产暴露瞬时快照 API。
fn snapshot(pool: &ProcessDescriptorPool) -> (usize, usize, usize, usize) {
    (
        pool.in_use_ipv4_pool.load(Ordering::Acquire),
        pool.in_use_ipv6.load(Ordering::Acquire),
        pool.in_use_aux.load(Ordering::Acquire),
        pool.in_use_total.load(Ordering::Acquire),
    )
}

/// 桌面和移动默认值均经同一自定义档案入口使用。
#[test]
fn desktop_and_mobile_profiles_match_frozen_limits() {
    let desktop = TraversalResourceProfile::Desktop.limit();
    assert_eq!(desktop.max_sockets, 160);
    assert_eq!(desktop.max_pps, 240);

    let mobile = TraversalResourceProfile::Custom(TraversalResourceLimit::MOBILE_DEFAULT).limit();
    assert_eq!(mobile.max_sockets, 64);
    assert_eq!(mobile.max_pps, 120);
}

/// 额外 socket 必须实际获批，取消和析构均释放全部分类配额。
#[tokio::test]
async fn pool_accounts_separately_and_releases_on_drop_or_cancel() {
    let pool = Arc::new(ProcessDescriptorPool::new(5));
    let budget = TraversalResourceBudget {
        limit: TraversalResourceProfile::Desktop.limit(),
        descriptor_pool: pool.clone(),
    };
    let primary = bind_resilient_udp_socket(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let v6 = bind_resilient_udp_socket(SocketAddr::from(([0u16; 8], 0)))
        .await
        .ok();

    let mut allocated = budget
        .allocate_round_sockets(primary, 6, true, v6, &CancellationToken::new())
        .await;
    assert_eq!(allocated.actual_ipv4_sockets, 6);
    assert_eq!(allocated.sockets.len(), 6);
    assert!(
        allocated
            .sockets
            .iter()
            .all(|s| s.local_addr().unwrap().is_ipv4())
    );
    assert_eq!(snapshot(&pool), (5, 0, 0, 5));
    assert_eq!(pool.budget - pool.in_use_total.load(Ordering::Acquire), 0);
    allocated.retain_ipv4_sockets(2);
    assert_eq!(allocated.sockets.len(), 2);
    assert_eq!(allocated.actual_ipv4_sockets, 2);
    assert_eq!(snapshot(&pool), (1, 0, 0, 1));
    drop(allocated);
    assert_eq!(snapshot(&pool), (0, 0, 0, 0));
    assert_eq!(pool.budget - pool.in_use_total.load(Ordering::Acquire), 5);

    let primary2 = bind_resilient_udp_socket(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let allocated_cancelled = budget
        .allocate_round_sockets(primary2, 10, true, None, &cancel)
        .await;
    assert_eq!(allocated_cancelled.actual_ipv4_sockets, 1);
    assert_eq!(allocated_cancelled.sockets.len(), 1);
    assert_eq!(snapshot(&pool), (0, 0, 0, 0));
    drop(allocated_cancelled);
}

/// 小额配额分别授予辅助或 IPv6，传入错误地址族不能冒充 IPv6。
#[tokio::test]
async fn optional_sockets_require_their_own_reservation() {
    let pool = Arc::new(ProcessDescriptorPool::new(1));
    let budget = TraversalResourceBudget {
        limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        descriptor_pool: pool.clone(),
    };
    let primary = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let wrong_family = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let allocated = budget
        .allocate_round_sockets(
            primary,
            1,
            true,
            Some(wrong_family),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(allocated.sockets.len(), 2);
    assert_eq!(snapshot(&pool), (0, 0, 1, 1));
    drop(allocated);
    assert_eq!(snapshot(&pool), (0, 0, 0, 0));

    if let Ok(v6) = UdpSocket::bind("[::1]:0").await {
        let primary = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let allocated = budget
            .allocate_round_sockets(primary, 1, false, Some(v6), &CancellationToken::new())
            .await;
        assert_eq!(allocated.sockets.len(), 2);
        assert!(allocated.sockets[1].local_addr().unwrap().is_ipv6());
        assert_eq!(snapshot(&pool), (0, 1, 0, 1));
        drop(allocated);
        assert_eq!(snapshot(&pool), (0, 0, 0, 0));
    }
}

/// 缩减 IPv4 池不能误删按独立类别预留的辅助与 IPv6 socket。
#[tokio::test]
async fn reducing_pool_preserves_optional_socket_families_and_reservations() {
    let pool = Arc::new(ProcessDescriptorPool::new(4));
    let budget = TraversalResourceBudget {
        limit: TraversalResourceLimit::DESKTOP_DEFAULT,
        descriptor_pool: pool.clone(),
    };
    let primary = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let ipv6 = UdpSocket::bind("[::1]:0").await.ok();
    let has_ipv6 = ipv6.is_some();
    let mut allocated = budget
        .allocate_round_sockets(primary, 3, true, ipv6, &CancellationToken::new())
        .await;
    assert_eq!(allocated.actual_ipv4_sockets, 3);
    assert_eq!(
        snapshot(&pool),
        (2, usize::from(has_ipv6), 1, 3 + usize::from(has_ipv6))
    );
    allocated.retain_ipv4_sockets(1);
    assert_eq!(allocated.sockets.len(), 2 + usize::from(has_ipv6));
    assert!(allocated.sockets[0].local_addr().unwrap().is_ipv4());
    assert!(allocated.sockets[1].local_addr().unwrap().is_ipv4());
    if has_ipv6 {
        assert!(allocated.sockets[2].local_addr().unwrap().is_ipv6());
    }
    assert_eq!(
        snapshot(&pool),
        (0, usize::from(has_ipv6), 1, 1 + usize::from(has_ipv6))
    );
    drop(allocated);
    assert_eq!(snapshot(&pool), (0, 0, 0, 0));
}

/// 零输入先归一化，套接字分配不应因 clamp 上下界颠倒崩溃。
#[tokio::test]
async fn zero_custom_limit_cannot_panic() {
    let budget = TraversalResourceBudget::for_profile(TraversalResourceProfile::Custom(
        TraversalResourceLimit {
            max_sockets: 0,
            max_pps: 0,
        },
    ));
    let primary = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let allocated = budget
        .allocate_round_sockets(primary, 20, false, None, &CancellationToken::new())
        .await;
    assert_eq!(allocated.actual_ipv4_sockets, 1);
    assert_eq!(budget.limit.max_pps, 1);
}
