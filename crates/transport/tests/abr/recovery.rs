//! 局域网抖动、拥塞恢复与画质档位切换的回归用例。
//!
//! @author kongweiguang

use super::*;

/// 回归测试：局域网直连（1ms 基线）偶发 Wi-Fi 25~45ms RTT 毛刺或单拍轻度抖动时，
/// 绝不误降码率造成画面忽糊忽清。
#[test]
fn lan_transient_wifi_jitter_never_cuts_bitrate() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 50_000,
        initial_bitrate_kbps: 25_000,
        min_fps: 30,
        max_fps: 60,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();

    // 先在干净 1ms 局域网稳住码率。
    for _ in 0..5 {
        let _ = abr.observe(&sample(TransportPathKind::DirectLan, 1, 0.0, 0, now));
        now += Duration::from_millis(300);
    }
    let baseline_bitrate = abr.current_bitrate_kbps();

    // 注入周期性 Wi-Fi 信标 42ms 单拍毛刺与偶尔单帧丢包，局域网码率必须稳如磐石不跌落。
    for round in 0..12 {
        let rtt = if round % 3 == 0 { 42 } else { 2 };
        let d = abr.observe(&sample(TransportPathKind::DirectLan, rtt, 0.0, 0, now));
        assert!(
            d.recommended_bitrate_kbps >= baseline_bitrate,
            "局域网偶发 42ms Wi-Fi 毛刺不应拉降码率：baseline={baseline_bitrate}, got={}",
            d.recommended_bitrate_kbps
        );
        now += Duration::from_millis(300);
    }
}

/// 回归测试：在同一带宽上限附近反复撞墙触发拥塞时，冷却保持期按指数退避拉长以消除锯齿震荡。
#[test]
fn repeated_congestion_near_ceiling_applies_exponential_backoff() {
    let mut abr = AbrController::new(AbrConfig {
        min_bitrate_kbps: 2_000,
        max_bitrate_kbps: 50_000,
        initial_bitrate_kbps: 20_000,
        recovery_hold_ticks: 2,
        ..AbrConfig::default()
    });
    let mut now = Instant::now();
    let _ = abr.observe(&sample(TransportPathKind::DirectWan, 20, 0.0, 0, now));
    now += Duration::from_millis(300);

    // 第一次在 20 Mbps 撞墙（10% 丢包）：之后统计从首次健康恢复到首次 AdditiveRecovery 间隔的 Steady 拍数。
    let _ = abr.observe(&sample(TransportPathKind::DirectWan, 150, 10.0, 0, now));
    let mut first_steady_ticks = 0u32;
    for _ in 0..15 {
        now += Duration::from_millis(300);
        let d = abr.observe(&sample(TransportPathKind::DirectWan, 20, 0.0, 0, now));
        if d.congestion_level == CongestionLevel::Healthy {
            if d.reason == AbrAdjustmentReason::Steady {
                first_steady_ticks += 1;
            } else if d.reason == AbrAdjustmentReason::AdditiveRecovery {
                break;
            }
        }
    }

    // 15 秒内再次在相近码率撞墙：指数退避后 Steady 保持期必须明显长于首次。
    now += Duration::from_millis(300);
    let _ = abr.observe(&sample(TransportPathKind::DirectWan, 150, 10.0, 0, now));
    let mut second_steady_ticks = 0u32;
    for _ in 0..20 {
        now += Duration::from_millis(300);
        let d = abr.observe(&sample(TransportPathKind::DirectWan, 20, 0.0, 0, now));
        if d.congestion_level == CongestionLevel::Healthy {
            if d.reason == AbrAdjustmentReason::Steady {
                second_steady_ticks += 1;
            } else if d.reason == AbrAdjustmentReason::AdditiveRecovery {
                break;
            }
        }
    }
    assert!(
        second_steady_ticks > first_steady_ticks,
        "反复撞墙应指数拉长稳态保持期防锯齿：first={first_steady_ticks}, second={second_steady_ticks}"
    );
}

/// 回归测试：1.5 秒滑动窗口丢包聚合器可滤除小样本 1/5=20% 伪尖刺，同时对大样本真实突发丢包即时直通。
#[test]
fn sliding_window_loss_filters_micro_spikes_and_preserves_real_bursts() {
    // 静态桌面窗口仅发 5 包丢 1 包（旧 50ms 算法会直接报 20% 严重丢包）：滑动聚合应显著抑制至 < 3%。
    let micro_spike = aggregate_sliding_loss_pct(5, 1, 5, 1, 0.0);
    assert!(
        micro_spike < 3.0,
        "5 包丢 1 包小样本伪尖刺不应触发严重拥塞，实际={micro_spike}%"
    );

    // 真实突发丢包（单周期发 40 包丢 6 包 = 15%）：必须绕过长窗惯性立即报出 15%。
    let real_burst = aggregate_sliding_loss_pct(400, 6, 40, 6, 0.0);
    assert!(
        (real_burst - 15.0).abs() < 0.05,
        "真实大样本突发丢包必须即时直通，实际={real_burst}%"
    );
}

/// 回归测试：还原真实 `host_pumps` 启动路径——当建链瞬间位于 `Connecting` 且将 `abr_cfg.initial_bitrate_kbps`
/// 压低至 2500 kbps 时，一旦 Iroh 完成打洞/发现切至 `DirectLan`，ABR 必须按档位中点（23.5 Mbps）立即跃迁，
/// 绝不能被低初始码率锁死在 2.5 Mbps 慢爬糊屏。
#[test]
fn connecting_low_initial_bitrate_still_jumps_to_profile_midpoint_on_lan_upgrade() {
    let balanced = StreamProfile::balanced();
    let mut cfg = AbrConfig::from_profile(&balanced);
    // 精确复现 `host_pumps.rs` 在 Connecting 瞬间写入 2500 kbps 初始码率的真实场景。
    cfg.initial_bitrate_kbps =
        initial_bitrate_for_path(&balanced, TransportPathKind::Connecting, 0);
    assert_eq!(cfg.initial_bitrate_kbps, 2_500);

    let mut abr = AbrController::new(cfg);
    let t0 = Instant::now();
    let first = abr.observe(&sample(TransportPathKind::Connecting, 25, 0.0, 0, t0));
    assert_eq!(first.recommended_bitrate_kbps, 2_500);

    // 250ms 后升级为 DirectLan：首拍必须跃迁至 balanced 中点 17_500 kbps & 60fps！
    let upgraded = abr.observe(&sample(
        TransportPathKind::DirectLan,
        2,
        0.0,
        0,
        t0 + Duration::from_millis(300),
    ));
    assert_eq!(upgraded.reason, AbrAdjustmentReason::PathChanged);
    assert_eq!(upgraded.recommended_bitrate_kbps, 17_500);
    assert_eq!(upgraded.recommended_fps, 60);
}

/// 回归测试：在局域网健康态下用户手动在控制中心上调画质/帧率（如从 8M/60fps 切到 120M/144fps），
/// `reconfigure_from_profile` 必须立刻响应提速而不让用户傻等数秒慢爬。
#[test]
fn manual_profile_upgrade_on_healthy_lan_boosts_immediately() {
    let mut low = StreamProfile::balanced();
    low.max_bitrate_kbps = 8_000;
    low.min_bitrate_kbps = 1_500;
    low.target_fps = 60;

    let mut abr = AbrController::from_profile(&low);
    let t0 = Instant::now();
    let _ = abr.observe(&sample(TransportPathKind::DirectLan, 2, 0.0, 0, t0));
    assert!(abr.current_bitrate_kbps() <= 8_000);
    assert_eq!(abr.current_fps(), 60);

    // 用户手动切至高刷游戏档位（144fps / 8..120 Mbps）：健康态下立即跃迁至新档位清晰码率与 144fps。
    let high = StreamProfile::high_refresh_game();
    abr.reconfigure_from_profile(&high);
    assert!(
        abr.current_bitrate_kbps() >= 60_000,
        "手动上调档位应立即提速，实际={}",
        abr.current_bitrate_kbps()
    );
    assert_eq!(abr.current_fps(), 144);
}

/// 回归测试：启动时绑定慢速 Relay（1200ms）与 500 kbps 首帧码率，若首拍即切到直连
/// 局域网（2ms），必须识别路径变化、重置旧 RTT/抖动基线并立即应用直连跃迁 boost。
#[test]
fn first_direct_sample_after_slow_relay_startup_resets_stale_rtt_and_boosts_immediately() {
    let balanced = StreamProfile::balanced();
    let mut cfg = AbrConfig::from_profile(&balanced);
    cfg.initial_bitrate_kbps = 500;
    let mut abr = AbrController::new_for_path(cfg, TransportPathKind::Relay, 1_200);
    assert_eq!(abr.current_bitrate_kbps(), 500);

    let t0 = Instant::now();
    let upgraded = abr.observe(&sample(TransportPathKind::DirectLan, 2, 0.0, 0, t0));
    assert_eq!(upgraded.reason, AbrAdjustmentReason::PathChanged);
    assert_eq!(upgraded.congestion_level, CongestionLevel::Healthy);
    assert_eq!(
        abr.smoothed_jitter_ms(),
        0.0,
        "首拍不得继承旧中继 1200ms 的人工抖动"
    );
    assert!(
        upgraded.recommended_bitrate_kbps >= balanced.min_bitrate_kbps,
        "首拍直连必须立即跃迁到档位下限以上: {}",
        upgraded.recommended_bitrate_kbps
    );
    assert!(
        upgraded.recommended_bitrate_kbps >= 17_500,
        "应直接应用均衡档中点跃迁: {}",
        upgraded.recommended_bitrate_kbps
    );

    // 同一启动路径的首拍不视为路径切换，保留启动 RTT 基线而不人为抖动；
    // 从 Connecting 首拍升级到 DirectLan 同样应重置并跃迁。
    let mut same_cfg = AbrConfig::from_profile(&balanced);
    same_cfg.initial_bitrate_kbps = 500;
    let mut relay_same =
        AbrController::new_for_path(same_cfg.clone(), TransportPathKind::Relay, 1_200);
    let same = relay_same.observe(&sample(TransportPathKind::Relay, 1_200, 0.0, 0, t0));
    assert_eq!(same.congestion_level, CongestionLevel::Healthy);
    assert_eq!(relay_same.smoothed_jitter_ms(), 0.0);

    let mut from_connecting =
        AbrController::new_for_path(same_cfg, TransportPathKind::Connecting, 0);
    let connecting_upgrade =
        from_connecting.observe(&sample(TransportPathKind::DirectLan, 2, 0.0, 0, t0));
    assert_eq!(connecting_upgrade.reason, AbrAdjustmentReason::PathChanged);
    assert!(connecting_upgrade.recommended_bitrate_kbps >= 17_500);
}

/// 回归测试：所有画质档位在慢速 Relay/Connecting（1000ms）被压至 500 kbps 后，
/// 一旦真实直连打通（DirectLan / DirectWan），首拍即恢复至不低于档位下限并明显高于中继码率。
#[test]
fn relay_or_connecting_high_floor_profiles_recover_immediately_on_direct_upgrade() {
    let profiles = [
        StreamProfile::balanced(),
        StreamProfile::office_true_color(),
        StreamProfile::high_refresh_game(),
        StreamProfile::ultra_hdr(),
    ];
    for profile in profiles {
        for relay_path in [TransportPathKind::Relay, TransportPathKind::Connecting] {
            for direct_path in [TransportPathKind::DirectLan, TransportPathKind::DirectWan] {
                let initial = initial_bitrate_for_path(&profile, relay_path, 1_000);
                let mut cfg = AbrConfig::from_profile(&profile);
                cfg.initial_bitrate_kbps = initial;
                let mut abr = AbrController::new(cfg);
                let t0 = Instant::now();
                let relay_decision = abr.observe(&sample(relay_path, 1_000, 0.0, 0, t0));
                assert!(
                    relay_decision.recommended_bitrate_kbps <= 500,
                    "慢速中继码率应压至 <=500 kbps，实际={}",
                    relay_decision.recommended_bitrate_kbps
                );

                let t1 = t0 + Duration::from_millis(300);
                let upgraded = abr.observe(&sample(direct_path, 2, 0.0, 0, t1));
                assert_eq!(upgraded.reason, AbrAdjustmentReason::PathChanged);
                assert!(
                    upgraded.recommended_bitrate_kbps >= profile.min_bitrate_kbps,
                    "{relay_path:?}->{direct_path:?} 首拍应恢复至档位下限以上: {} < {}",
                    upgraded.recommended_bitrate_kbps,
                    profile.min_bitrate_kbps
                );
                assert!(
                    upgraded.recommended_bitrate_kbps > relay_decision.recommended_bitrate_kbps,
                    "直连首拍码率必须高于中继保活码率"
                );
                assert!(upgraded.recommended_fps >= 30);
            }
        }
    }
}

/// 验证 `resolve_relay_cap_policy` 仅在非空自定义 URL 列表下启用自定义上限，
/// 对 `DefaultN0`、`Disabled` 与空白/纯空格自定义列表均安全回退为 `PublicDefault`。
#[test]
fn custom_relay_cap_policy_resolution_and_public_default_guard() {
    use nndesk_application::ports::transport::RelayPolicy;
    use nndesk_transport::{RelayCapPolicy, resolve_relay_cap_policy};

    assert_eq!(
        resolve_relay_cap_policy(&RelayPolicy::DefaultN0, 50_000),
        RelayCapPolicy::PublicDefault
    );
    assert_eq!(
        resolve_relay_cap_policy(&RelayPolicy::Disabled, 50_000),
        RelayCapPolicy::PublicDefault
    );
    assert_eq!(
        resolve_relay_cap_policy(&RelayPolicy::Custom(vec![]), 32_000),
        RelayCapPolicy::PublicDefault
    );
    assert_eq!(
        resolve_relay_cap_policy(&RelayPolicy::Custom(vec!["   ".to_owned()]), 32_000),
        RelayCapPolicy::PublicDefault
    );
    assert_eq!(
        resolve_relay_cap_policy(
            &RelayPolicy::Custom(vec!["https://relay.example.com".to_owned()]),
            1_000
        ),
        RelayCapPolicy::Custom { cap_kbps: 1_000 }
    );
    assert_eq!(
        resolve_relay_cap_policy(
            &RelayPolicy::Custom(vec!["https://relay.example.com".to_owned()]),
            500
        ),
        RelayCapPolicy::Custom { cap_kbps: 1_000 }
    );
    assert_eq!(RelayCapPolicy::PublicDefault.cap_kbps(), 4_000);
    assert_eq!(
        resolve_relay_cap_policy(
            &RelayPolicy::Custom(vec!["https://relay.example.com".to_owned()]),
            90_000
        ),
        RelayCapPolicy::Custom { cap_kbps: 50_000 }
    );
    assert_eq!(
        resolve_relay_cap_policy(
            &RelayPolicy::Custom(vec!["https://relay.example.com".to_owned()]),
            20_000
        ),
        RelayCapPolicy::Custom { cap_kbps: 20_000 }
    );
}

/// 回归测试：已知公共 Iroh/N0 中继域名、混填列表及畸形/歧义 URL 均不得绕过 4 Mbps 保护。
#[test]
fn resolve_relay_cap_policy_blocks_public_n0_mixed_and_invalid_urls() {
    use nndesk_application::ports::transport::RelayPolicy;
    use nndesk_transport::{RelayCapPolicy, resolve_relay_cap_policy};

    for blocked in [
        vec!["https://iroh.link"],
        vec!["https://use1-1.relay.n0.iroh.link."],
        vec!["https://euc1-1.relay.n0.iroh.link"],
        vec!["https://use1-1.relay.n0.iroh-canary.iroh.link"],
        vec!["HTTPS://USE1-1.RELAY.N0.IROH.LINK./"],
        vec!["https://user:pass@use1-1.relay.n0.iroh.link:443/"],
        vec![
            "https://relay.example.com",
            "https://use1-1.relay.n0.iroh.link.",
        ],
        vec!["https://relay.example.com, https://euc1-1.relay.n0.iroh.link"],
        vec!["https://relay.example.com", "not-a-valid-url"],
        vec!["ftp://relay.example.com"],
        vec!["relay.example.com"],
    ] {
        let urls = blocked.into_iter().map(str::to_owned).collect();
        assert_eq!(
            resolve_relay_cap_policy(&RelayPolicy::Custom(urls), 32_000),
            RelayCapPolicy::PublicDefault,
            "must block public/mixed/invalid relay URL from custom cap"
        );
    }

    for allowed in [
        vec!["https://relay.example.com/"],
        vec!["HTTPS://RELAY.EXAMPLE.COM/"],
        vec!["https://relay.example.com."],
        vec!["https://192.0.2.10:3340"],
        vec!["https://[2001:db8::1]:3340/"],
        vec!["https://myiroh.link"],
        vec!["https://relay.example.com", "   "],
    ] {
        let urls = allowed.into_iter().map(str::to_owned).collect();
        assert_eq!(
            resolve_relay_cap_policy(&RelayPolicy::Custom(urls), 24_000),
            RelayCapPolicy::Custom { cap_kbps: 24_000 },
            "valid self-hosted relay URL must keep custom cap"
        );
    }
}

/// 验证 `PublicDefault` 与 `Custom`（4/8/16/20/50 Mbps）在全部 RTT 边界处的码率与帧率阶梯。
#[test]
fn custom_relay_cap_rtt_and_fps_ladders_across_boundaries() {
    use nndesk_transport::{RelayCapPolicy, initial_bitrate_for_path_with_relay};

    let mut ultra = StreamProfile::ultra_hdr();
    ultra.max_bitrate_kbps = 60_000;
    ultra.target_fps = 120;

    // PublicDefault 保持原有 4000/3000/2000/1000/500 与 <= 30 fps 保护线。
    let pub_cfg = AbrConfig::from_profile_with_relay(&ultra, RelayCapPolicy::PublicDefault);
    for (rtt, exp_cap, exp_fps) in [
        (149, 4_000, 30),
        (150, 3_000, 30),
        (249, 3_000, 30),
        (250, 2_000, 30),
        (499, 2_000, 30),
        (500, 1_000, 20),
        (999, 1_000, 20),
        (1_000, 500, 15),
    ] {
        let (_, cap) = pub_cfg.effective_path_bitrate_bounds(TransportPathKind::Relay, rtt);
        let (_, max_fps) = pub_cfg.effective_path_fps_bounds(TransportPathKind::Relay, rtt);
        assert_eq!(cap, exp_cap, "PublicDefault rtt={rtt}");
        assert_eq!(max_fps, exp_fps, "PublicDefault fps rtt={rtt}");
    }

    // Custom 4/8/16/20/50 Mbps RTT 与 FPS 阶梯。
    for (custom_cap, cases) in [
        (
            4_000,
            [
                (149, 4_000, 30),
                (150, 3_000, 30),
                (249, 3_000, 30),
                (250, 2_000, 30),
                (499, 2_000, 30),
                (500, 1_000, 20),
                (999, 1_000, 20),
                (1_000, 500, 15),
            ],
        ),
        (
            8_000,
            [
                (149, 8_000, 60),
                (150, 6_000, 45),
                (249, 6_000, 45),
                (250, 4_000, 30),
                (499, 4_000, 30),
                (500, 1_000, 20),
                (999, 1_000, 20),
                (1_000, 500, 15),
            ],
        ),
        (
            16_000,
            [
                (149, 16_000, 60),
                (150, 12_000, 45),
                (249, 12_000, 45),
                (250, 8_000, 30),
                (499, 8_000, 30),
                (500, 1_000, 20),
                (999, 1_000, 20),
                (1_000, 500, 15),
            ],
        ),
        (
            20_000,
            [
                (149, 20_000, 60),
                (150, 15_000, 45),
                (249, 15_000, 45),
                (250, 10_000, 30),
                (499, 10_000, 30),
                (500, 1_000, 20),
                (999, 1_000, 20),
                (1_000, 500, 15),
            ],
        ),
        (
            50_000,
            [
                (149, 50_000, 60),
                (150, 37_500, 45),
                (249, 37_500, 45),
                (250, 25_000, 30),
                (499, 25_000, 30),
                (500, 1_000, 20),
                (999, 1_000, 20),
                (1_000, 500, 15),
            ],
        ),
    ] {
        let policy = RelayCapPolicy::Custom {
            cap_kbps: custom_cap,
        };
        let cfg = AbrConfig::from_profile_with_relay(&ultra, policy);
        for (rtt, exp_cap, exp_fps) in cases {
            let (floor, cap) = cfg.effective_path_bitrate_bounds(TransportPathKind::Relay, rtt);
            let (_, max_fps) = cfg.effective_path_fps_bounds(TransportPathKind::Relay, rtt);
            assert_eq!(cap, exp_cap, "Custom {custom_cap} rtt={rtt}");
            assert_eq!(max_fps, exp_fps, "Custom {custom_cap} fps rtt={rtt}");
            let init =
                initial_bitrate_for_path_with_relay(&ultra, TransportPathKind::Relay, rtt, policy);
            assert!((floor..=cap).contains(&init));
        }
    }

    // 自建中继冷启动统一遵循 min(1_800, 0.70 * custom_cap)，避免在受限带宽 VPS 上以 8–16 Mbps 打爆队列。
    assert_eq!(
        initial_bitrate_for_path_with_relay(
            &ultra,
            TransportPathKind::Relay,
            80,
            RelayCapPolicy::Custom { cap_kbps: 16_000 }
        ),
        1_800
    );
    assert_eq!(
        initial_bitrate_for_path_with_relay(
            &ultra,
            TransportPathKind::Relay,
            180,
            RelayCapPolicy::Custom { cap_kbps: 16_000 }
        ),
        1_800
    );
    assert_eq!(
        initial_bitrate_for_path_with_relay(
            &ultra,
            TransportPathKind::Relay,
            50,
            RelayCapPolicy::Custom { cap_kbps: 2_664 }
        ),
        1_800
    );
    assert_eq!(
        initial_bitrate_for_path_with_relay(
            &ultra,
            TransportPathKind::Relay,
            50,
            RelayCapPolicy::Custom { cap_kbps: 1_500 }
        ),
        1_050
    );
    assert_eq!(
        initial_bitrate_for_path_with_relay(
            &ultra,
            TransportPathKind::Relay,
            50,
            RelayCapPolicy::Custom { cap_kbps: 1_000 }
        ),
        700
    );
}

/// 验证即使自建中继上限配置为 50 Mbps，`Connecting` 路径仍始终保持保守的 `<= 2500 kbps` 与 `<= 30 fps`。
#[test]
fn connecting_remains_conservative_even_with_50mbps_custom_relay_cap() {
    use nndesk_transport::{RelayCapPolicy, initial_bitrate_for_path_with_relay};

    let policy = RelayCapPolicy::Custom { cap_kbps: 50_000 };
    let ultra = StreamProfile::ultra_hdr();
    let cfg = AbrConfig::from_profile_with_relay(&ultra, policy);
    assert_eq!(cfg.path_bitrate_cap(TransportPathKind::Connecting), 2_500);

    for (rtt, exp_cap, exp_fps) in [
        (50, 2_500, 30),
        (249, 2_500, 30),
        (250, 2_000, 30),
        (500, 1_000, 20),
        (1_000, 500, 15),
    ] {
        let (_, cap) = cfg.effective_path_bitrate_bounds(TransportPathKind::Connecting, rtt);
        let (_, max_fps) = cfg.effective_path_fps_bounds(TransportPathKind::Connecting, rtt);
        assert_eq!(cap, exp_cap, "Connecting rtt={rtt}");
        assert_eq!(max_fps, exp_fps, "Connecting fps rtt={rtt}");
        assert!(
            initial_bitrate_for_path_with_relay(&ultra, TransportPathKind::Connecting, rtt, policy)
                <= exp_cap
        );
    }
}

/// 验证热重配保留 `Custom` 中继上限，以及 `set_relay_cap_policy` 下调即时钳位、上调平滑恢复且不重置 RTT 基线。
#[test]
fn custom_relay_cap_preserved_across_reconfigure_and_live_policy_updates() {
    use nndesk_transport::RelayCapPolicy;

    let policy_24m = RelayCapPolicy::Custom { cap_kbps: 24_000 };
    let balanced = StreamProfile::balanced();
    let mut cfg = AbrConfig::from_profile_with_relay(&balanced, policy_24m);
    cfg.initial_bitrate_kbps = 20_000;
    let mut abr = AbrController::new_for_path(cfg, TransportPathKind::Relay, 60);
    let t0 = Instant::now();
    let _ = abr.observe(&sample(TransportPathKind::Relay, 60, 0.0, 0, t0));
    let _ = abr.observe(&sample(
        TransportPathKind::Relay,
        68,
        0.0,
        0,
        t0 + Duration::from_millis(300),
    ));
    assert!(abr.baseline_rtt_ms().is_some());
    let jitter_before = abr.smoothed_jitter_ms();

    // 热切换 Profile 不得将自建中继策略重置回 PublicDefault。
    let mut office = StreamProfile::office_true_color();
    office.max_bitrate_kbps = 40_000;
    abr.reconfigure_from_profile(&office);
    assert_eq!(abr.relay_cap_policy(), policy_24m);
    assert_eq!(
        abr.effective_bitrate_cap_for(TransportPathKind::Relay, 68),
        24_000
    );

    abr.reconfigure_for_path(&balanced, TransportPathKind::Relay, 68);
    assert_eq!(abr.relay_cap_policy(), policy_24m);
    assert_eq!(
        abr.effective_bitrate_cap_for(TransportPathKind::Relay, 68),
        24_000
    );

    // 下调上限至 8 Mbps：立即钳制当前码率，保留 RTT 基线。
    let _ = abr.observe(&sample(
        TransportPathKind::Relay,
        60,
        0.0,
        0,
        t0 + Duration::from_millis(600),
    ));
    let _ = abr.observe(&sample(
        TransportPathKind::Relay,
        70,
        0.0,
        0,
        t0 + Duration::from_millis(900),
    ));
    let baseline_before_change = abr.baseline_rtt_ms();
    let jitter_before_change = abr.smoothed_jitter_ms();
    abr.set_relay_cap_policy(RelayCapPolicy::Custom { cap_kbps: 8_000 });
    assert_eq!(abr.current_bitrate_kbps(), 8_000);
    assert_eq!(abr.baseline_rtt_ms(), baseline_before_change);
    assert_eq!(abr.smoothed_jitter_ms(), jitter_before_change);
    let _ = jitter_before;

    // 切回 PublicDefault：立即压至 4 Mbps 与 <= 30 fps。
    abr.set_relay_cap_policy(RelayCapPolicy::PublicDefault);
    assert_eq!(abr.current_bitrate_kbps(), 4_000);
    assert!(abr.current_fps() <= 30);

    // 上调回 16 Mbps：不瞬跳，交由 AIMD 平滑爬升。
    abr.set_relay_cap_policy(RelayCapPolicy::Custom { cap_kbps: 16_000 });
    assert_eq!(abr.current_bitrate_kbps(), 4_000);
    let next = abr.observe(&sample(
        TransportPathKind::Relay,
        60,
        0.0,
        0,
        t0 + Duration::from_millis(1_200),
    ));
    assert!(next.recommended_bitrate_kbps > 4_000);
    assert!(next.recommended_bitrate_kbps < 16_000);
}

/// 验证高上限（50 Mbps）自建中继在静止衰减后唤醒时软启动上限收敛至 <= 12 Mbps，
/// 防止 QUIC 空闲衰减后的首拍洪峰冲爆发送队列，并在持续运动时平滑恢复爬升。
#[test]
fn custom_relay_50mbps_idle_wakeup_soft_caps_at_12mbps() {
    use nndesk_transport::{AbrLinkActivity, RelayCapPolicy};

    let mut ultra = StreamProfile::ultra_hdr();
    ultra.max_bitrate_kbps = 60_000;
    ultra.target_fps = 60;
    let mut cfg =
        AbrConfig::from_profile_with_relay(&ultra, RelayCapPolicy::Custom { cap_kbps: 50_000 });
    cfg.initial_bitrate_kbps = 45_000;
    let mut abr = AbrController::new_for_path(cfg, TransportPathKind::Relay, 40);
    assert_eq!(abr.current_bitrate_kbps(), 45_000);

    let t0 = Instant::now();
    // 连续静止窗口触发 BBR 空闲衰减收敛（受单步平滑斜率约束逐步收敛至 <= 12 Mbps）。
    let mut last_idle = 45_000;
    for tick in 0..10u64 {
        let decision = abr.observe_with_activity(
            &sample(
                TransportPathKind::Relay,
                40,
                0.0,
                0,
                t0 + Duration::from_millis(tick * 300),
            ),
            AbrLinkActivity::idle_or_keepalive(40.0, 0, 0),
        );
        last_idle = decision.recommended_bitrate_kbps;
    }
    assert_eq!(
        last_idle, 12_000,
        "50 Mbps 自建中继静止衰减后必须平滑收敛封顶 12 Mbps"
    );

    // 恢复持续运动后应平滑爬升且不超过 50 Mbps。
    let wakeup = abr.observe_with_activity(
        &sample(
            TransportPathKind::Relay,
            40,
            0.0,
            0,
            t0 + Duration::from_millis(3_300),
        ),
        AbrLinkActivity::active_motion(40.0, 120, 15),
    );
    assert!(wakeup.recommended_bitrate_kbps > 12_000);
    assert!(wakeup.recommended_bitrate_kbps <= 15_000);
}

/// 验证冷启动从 DirectLan 回落至 Custom Relay 时直接锚定保守种子（<= 1_800 / 0.70 * cap），
/// 同路径切高画质保留已验证健康码率而不突跳，以及 2_000 kbps 边界处加性恢复斜率完全连续。
#[test]
fn custom_relay_cold_seed_healthy_profile_preservation_and_continuous_2mbps_recovery() {
    use nndesk_transport::RelayCapPolicy;

    let policy = RelayCapPolicy::Custom { cap_kbps: 16_000 };
    let mut cfg = AbrConfig::from_profile_with_relay(&StreamProfile::balanced(), policy);
    cfg.initial_bitrate_kbps = 24_000;
    let mut abr = AbrController::new_for_path(cfg, TransportPathKind::DirectLan, 3);
    let mut now = Instant::now();
    let _ = abr.observe(&sample(TransportPathKind::DirectLan, 3, 0.0, 0, now));

    // DirectLan -> Custom Relay 冷切必须直接落到 1_800 kbps，而非 16_000 kbps。
    now += Duration::from_millis(300);
    let entered = abr.observe(&sample(TransportPathKind::Relay, 60, 0.0, 0, now));
    assert_eq!(entered.reason, AbrAdjustmentReason::PathChanged);
    assert_eq!(entered.recommended_bitrate_kbps, 1_800);

    // 连续健康拍后已验证码率，同路径上调至 Ultra 档位不得把健康 2 Mbps 左右码率瞬间跳回 16 Mbps。
    for _ in 0..4 {
        now += Duration::from_millis(300);
        let _ = abr.observe(&sample(TransportPathKind::Relay, 60, 0.0, 0, now));
    }
    let validated_before_profile = abr.current_bitrate_kbps();
    assert!(validated_before_profile < 4_000);
    abr.reconfigure_from_profile(&StreamProfile::ultra_hdr());
    assert_eq!(abr.current_bitrate_kbps(), validated_before_profile);

    // 校验 1_990 -> 2_010 kbps 跨边界单步恢复增量连续，消除旧 200 -> 500 kbps 阶跃跳变。
    let step_for = |start_kbps: u32| -> u32 {
        let mut c = AbrConfig::from_profile_with_relay(
            &StreamProfile::balanced(),
            RelayCapPolicy::Custom { cap_kbps: 8_000 },
        );
        c.initial_bitrate_kbps = start_kbps;
        let mut ctrl = AbrController::new_for_path(c, TransportPathKind::Relay, 40);
        let t0 = Instant::now();
        let d = ctrl.observe(&sample(TransportPathKind::Relay, 40, 0.0, 0, t0));
        d.recommended_bitrate_kbps.saturating_sub(start_kbps)
    };
    let step_1990 = step_for(1_990);
    let step_2010 = step_for(2_010);
    assert!(
        step_2010 < 250 && step_2010.abs_diff(step_1990) <= 20,
        "2_000 kbps 边界步长必须连续无跳变：1990->{step_1990}, 2010->{step_2010}"
    );
}
