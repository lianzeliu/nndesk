//! 原子拓扑重置代际追踪回归测试：
//! 验证仅显式虚拟屏/独占切换、卸载、物理恢复与断线清理会原子推进 `topology_reset_generation`
//! 并在 `pending_delivery` 中置位 `reset_injector_topology`；后台漂移探测即便存在虚拟屏也保持 `false`。
//!
//! @author kongweiguang

#[allow(dead_code)]
#[path = "support/reconnect_harness.rs"]
mod reconnect_harness;
#[allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use std::time::{Duration, Instant};

use chrono::Utc;
use nndesk_application::{
    ControlMessage, DisplayDescriptor, SessionTopologySyncState, ShutdownDeadline,
    ports::media::VirtualDisplayHandle,
};
use nndesk_domain::VirtualDisplayMode;

use crate::reconnect_harness::{
    NoopInjector, SpyVirtualDisplayPort, build_host, connect_pair_with_host_transport, endpoint_id,
};
use crate::support::MemoryPeerTransport;

/// 构造唯一命名的虚拟显示器描述符，供多会话拓扑切换与漂移提交断言使用。
fn virtual_display(
    id: u16,
    name: &str,
    width: u32,
    height: u32,
    primary: bool,
) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        name: name.to_owned(),
        model_name: Some("MttVDD".to_owned()),
        width,
        height,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: primary,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

/// 构造两路活跃桌面会话，复用真实握手路径以验证多会话重置代际可见性。
async fn establish_session(
    host: &std::sync::Arc<nndesk_application::HostSessionOrchestrator>,
    pin: &str,
    peer_label: &str,
) -> nndesk_application::HostSessionRecord {
    let (viewer_tx, host_rx) =
        MemoryPeerTransport::pair(endpoint_id(peer_label), endpoint_id("reset_host"));
    let (_, res) = connect_pair_with_host_transport(
        host,
        endpoint_id(peer_label),
        endpoint_id("reset_host"),
        Box::new(viewer_tx),
        Box::new(host_rx),
        pin,
        nndesk_application::CodecCapabilities::baseline(),
    )
    .await;
    res.expect("establish desktop session")
}

/// 验证后台漂移探测（`commit_probe` / `try_commit_drifted_displays`）在虚拟屏存在时绝不触发重置，
/// 而显式控制提交、卸载、还原与断线恢复均原子推进 `topology_reset_generation` 并在同步后收敛回 `false`。
#[tokio::test]
async fn explicit_transitions_set_reset_flag_while_drift_probes_preserve_quarantine() {
    let port = SpyVirtualDisplayPort::new();
    let host = build_host(port);
    let pin = host
        .rotate_temporary_pin([9, 8, 7, 6, 5, 4, 3, 2], Utc::now(), 600, false)
        .expect("rotate pin")
        .code()
        .to_owned();
    let rec_a = establish_session(&host, &pin, "reset_viewer_a").await;
    let rec_b = establish_session(&host, &pin, "reset_viewer_b").await;
    let mut injector = NoopInjector;

    // 初始状态 reset_gen == 0，startup 同步只刷新而不重置。
    let (init_gen, init_reset_gen, _) = host.displays_with_generation_and_reset();
    assert_eq!(init_reset_gen, 0);
    let mut sync_a = SessionTopologySyncState::for_startup();
    let init_pending = sync_a
        .pending_delivery(&host, rec_a.session_id)
        .expect("startup pending");
    assert_eq!(init_pending.generation, init_gen);
    assert!(init_pending.sync_injector);
    assert!(!init_pending.reset_injector_topology);
    sync_a.mark_injector_synced(init_gen);
    sync_a.mark_delivered(init_gen);
    let mut sync_b = SessionTopologySyncState::new(init_gen);

    // 1. 挂载独占虚拟屏并通过显式控制提交原子推进 topology_reset_generation。
    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::RequestVirtualDisplay {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: true,
        },
        &mut injector,
    )
    .expect("attach exclusive virtual display");
    let (attach_base_gen, raw_handle): (u64, VirtualDisplayHandle) = host
        .active_display_attachment(rec_a.session_id)
        .expect("active attachment");
    let virt_name = raw_handle
        .device_name()
        .expect("handle device name")
        .to_owned();
    let virt_0 = virtual_display(0, &virt_name, 1920, 1080, true);
    let explicit_gen = host
        .try_commit_control_displays_with_reset(
            rec_a.session_id,
            attach_base_gen,
            vec![virt_0.clone()],
            Some((&raw_handle, 0)),
            true,
        )
        .expect("explicit virtual display commit");
    let (cur_gen, reset_gen, _) = host.displays_with_generation_and_reset();
    assert_eq!(cur_gen, explicit_gen);
    assert_eq!(reset_gen, explicit_gen);

    let a_explicit = sync_a
        .pending_delivery(&host, rec_a.session_id)
        .expect("A sees explicit reset");
    assert!(a_explicit.sync_injector);
    assert!(a_explicit.reset_injector_topology);
    sync_a.mark_injector_synced(explicit_gen);
    sync_a.mark_delivered(explicit_gen);

    // 2. 在会话 B 尚未同步 explicit_gen 前，后台漂移探测提交 explicit_gen + 1：
    //    - topology_reset_generation 不得前进；
    //    - 已同步到 explicit_gen 的会话 A 看到 reset_injector_topology == false；
    //    - 尚未跨过 explicit_gen 的会话 B 仍必须收到 reset_injector_topology == true。
    let mut drifted = virt_0.clone();
    drifted.width = 1600;
    drifted.height = 900;
    let now = Instant::now();
    assert!(sync_a.should_probe_drift(now, Duration::ZERO, false, true));
    let drift_gen = sync_a
        .commit_probe(&host, rec_a.session_id, explicit_gen, vec![drifted.clone()])
        .expect("commit drift probe with virtual display present");
    let (after_drift_gen, after_drift_reset_gen, _) = host.displays_with_generation_and_reset();
    assert_eq!(after_drift_gen, drift_gen);
    assert_eq!(after_drift_reset_gen, explicit_gen);

    let a_drift = sync_a
        .pending_delivery(&host, rec_a.session_id)
        .expect("A receives drift update");
    assert!(a_drift.sync_injector);
    assert!(
        !a_drift.reset_injector_topology,
        "虚拟屏存在时的后台漂移提交绝不能触发 reset_injector_topology"
    );
    sync_a.mark_injector_synced(drift_gen);
    sync_a.mark_delivered(drift_gen);

    let b_pending = sync_b
        .pending_delivery(&host, rec_b.session_id)
        .expect("B has not crossed explicit reset yet");
    assert_eq!(b_pending.generation, drift_gen);
    assert!(b_pending.reset_injector_topology);
    sync_b.mark_injector_synced(drift_gen);
    sync_b.mark_delivered(drift_gen);

    // B 跨过重置代际后，再次后台漂移提交必须返回 false。
    let mut drifted_again = drifted.clone();
    drifted_again.width = 1280;
    drifted_again.height = 720;
    let drift_gen_2 = host
        .try_commit_drifted_displays(rec_a.session_id, drift_gen, vec![drifted_again])
        .expect("second drift probe");
    let b_drift_2 = sync_b
        .pending_delivery(&host, rec_b.session_id)
        .expect("B sees second drift");
    assert_eq!(b_drift_2.generation, drift_gen_2);
    assert!(!b_drift_2.reset_injector_topology);
    sync_b.mark_injector_synced(drift_gen_2);
    sync_b.mark_delivered(drift_gen_2);
    sync_a.mark_injector_synced(drift_gen_2);
    sync_a.mark_delivered(drift_gen_2);

    // 3. 普通 update_displays 和非重置控制提交不推进 topology_reset_generation。
    let plain_gen = host
        .try_commit_control_displays_with_reset(
            rec_a.session_id,
            drift_gen_2,
            vec![virt_0.clone()],
            None,
            false,
        )
        .expect("normal display mode commit");
    assert_eq!(host.displays_with_generation_and_reset().1, explicit_gen);
    assert!(
        !sync_a
            .pending_delivery(&host, rec_a.session_id)
            .expect("A sees plain mode update")
            .reset_injector_topology
    );
    sync_a.mark_injector_synced(plain_gen);
    sync_a.mark_delivered(plain_gen);

    // 4. 显式 DetachVirtualDisplay 与 RestoreDisplays 均原子推进 topology_reset_generation。
    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::DetachVirtualDisplay { display_id: 0 },
        &mut injector,
    )
    .expect("detach virtual display");
    let (detach_gen, detach_reset_gen, _) = host.displays_with_generation_and_reset();
    assert_eq!(detach_reset_gen, detach_gen);
    assert!(
        sync_a
            .pending_delivery(&host, rec_a.session_id)
            .expect("A sees detach reset")
            .reset_injector_topology
    );
    sync_a.mark_injector_synced(detach_gen);
    sync_a.mark_delivered(detach_gen);

    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut injector,
    )
    .expect("attach second exclusive display");
    let (before_restore_gen, before_restore_handle) = host
        .active_display_attachment(rec_a.session_id)
        .expect("second attachment");
    let second_name = before_restore_handle
        .device_name()
        .expect("second handle device name")
        .to_owned();
    let committed_second = host
        .try_commit_control_displays_with_reset(
            rec_a.session_id,
            before_restore_gen,
            vec![virtual_display(0, &second_name, 1920, 1080, true)],
            Some((&before_restore_handle, 0)),
            true,
        )
        .expect("commit second exclusive");
    sync_a.mark_injector_synced(committed_second);
    sync_a.mark_delivered(committed_second);
    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::RestoreDisplays,
        &mut injector,
    )
    .expect("restore displays");
    let (restore_gen, restore_reset_gen, _) = host.displays_with_generation_and_reset();
    assert_eq!(restore_reset_gen, restore_gen);
    assert!(
        sync_a
            .pending_delivery(&host, rec_a.session_id)
            .expect("A sees restore reset")
            .reset_injector_topology
    );
    sync_a.mark_injector_synced(restore_gen);
    sync_a.mark_delivered(restore_gen);

    // 5. 拥有虚拟屏的会话断开并由 slot_ownership 清理恢复时，剩余会话收到 reset_injector_topology == true。
    host.handle_control_message(
        rec_a.session_id,
        &ControlMessage::RequestVirtualDisplay {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: true,
        },
        &mut injector,
    )
    .expect("attach third exclusive display");
    let (before_disc_gen, before_disc_handle) = host
        .active_display_attachment(rec_a.session_id)
        .expect("third attachment");
    let third_name = before_disc_handle
        .device_name()
        .expect("third handle device name")
        .to_owned();
    let committed_third = host
        .try_commit_control_displays_with_reset(
            rec_a.session_id,
            before_disc_gen,
            vec![virtual_display(0, &third_name, 1920, 1080, true)],
            Some((&before_disc_handle, 0)),
            true,
        )
        .expect("commit third exclusive");
    sync_b.mark_injector_synced(committed_third);
    sync_b.mark_delivered(committed_third);
    host.disconnect_session(
        rec_a.session_id,
        "test disconnect",
        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
    )
    .await
    .expect("disconnect A");
    let (after_disc_gen, after_disc_reset_gen, _) = host.displays_with_generation_and_reset();
    assert_eq!(after_disc_reset_gen, after_disc_gen);
    assert!(
        sync_b
            .pending_delivery(&host, rec_b.session_id)
            .expect("B sees disconnect restore reset")
            .reset_injector_topology
    );
}

/// 验证受控显示拓扑变更围栏、待重置时间窗（含身份变化判定与过期清理）及未确认挂载回滚重置代际。
#[tokio::test]
async fn controlled_topology_fence_defers_drift_and_promotes_single_identity_change_reset() {
    let port = SpyVirtualDisplayPort::new();
    let host = build_host(port);
    let pin = host
        .rotate_temporary_pin([1, 3, 5, 7, 9, 2, 4, 6], Utc::now(), 600, false)
        .expect("rotate pin")
        .code()
        .to_owned();
    let rec = establish_session(&host, &pin, "fence_viewer").await;
    let mut injector = NoopInjector;
    let (base_gen, base_reset_gen, initial_displays) = host.displays_with_generation_and_reset();
    assert_eq!(base_reset_gen, 0);
    let mut sync = SessionTopologySyncState::new(base_gen);

    // 1. 嵌套受控变更围栏持有期间，后台漂移提交必须返回 None，显式控制提交仍可正常推进。
    let guard_outer = host.begin_controlled_topology_transition();
    let guard_inner = host.begin_controlled_topology_transition();
    assert!(host.is_controlled_topology_transition_active());
    let mut resized = initial_displays.clone();
    resized[0].width = 1280;
    resized[0].height = 720;
    assert!(
        host.try_commit_drifted_displays(rec.session_id, base_gen, resized.clone())
            .is_none(),
        "受控变更围栏持有期间必须延后后台漂移提交"
    );
    drop(guard_inner);
    assert!(
        host.is_controlled_topology_transition_active(),
        "嵌套内层守卫释放后外层围栏仍须保持有效"
    );
    assert!(
        host.try_commit_drifted_displays(rec.session_id, base_gen, resized.clone())
            .is_none()
    );

    let explicit_gen = host
        .try_commit_control_displays_with_reset(
            rec.session_id,
            base_gen,
            resized.clone(),
            None,
            true,
        )
        .expect("显式控制提交不受后台漂移围栏阻塞");
    assert_eq!(host.displays_with_generation_and_reset().1, explicit_gen);
    sync.mark_injector_synced(explicit_gen);
    sync.mark_delivered(explicit_gen);

    drop(guard_outer);
    assert!(!host.is_controlled_topology_transition_active());

    // 2. 围栏释放后后台漂移提交恢复正常且默认不触发重置。
    let mut resized_2 = resized.clone();
    resized_2[0].width = 1600;
    resized_2[0].height = 900;
    let unblocked_gen = host
        .try_commit_drifted_displays(rec.session_id, explicit_gen, resized_2.clone())
        .expect("围栏释放后漂移提交必须恢复");
    assert_eq!(host.displays_with_generation_and_reset().1, explicit_gen);
    assert!(
        !sync
            .pending_delivery(&host, rec.session_id)
            .expect("pending after unblock")
            .reset_injector_topology
    );
    sync.mark_injector_synced(unblocked_gen);
    sync.mark_delivered(unblocked_gen);

    // 3. 待重置窗口内纯分辨率变化不触发重置且不消耗窗口；随后身份变化仅触发一次重置并消费窗口。
    host.mark_controlled_topology_reset_pending(Duration::from_secs(10));
    let mut pure_resize = resized_2.clone();
    pure_resize[0].width = 1920;
    pure_resize[0].height = 1080;
    let resize_gen = host
        .try_commit_drifted_displays(rec.session_id, unblocked_gen, pure_resize.clone())
        .expect("pure resize drift");
    assert_eq!(host.displays_with_generation_and_reset().1, explicit_gen);
    sync.mark_injector_synced(resize_gen);
    sync.mark_delivered(resize_gen);

    let replaced = vec![virtual_display(0, r"\\.\DISPLAY9", 1920, 1080, true)];
    let reset_drift_gen = host
        .try_commit_drifted_displays(rec.session_id, resize_gen, replaced.clone())
        .expect("identity change drift promotes reset");
    assert_eq!(host.displays_with_generation_and_reset().1, reset_drift_gen);
    assert!(
        sync.pending_delivery(&host, rec.session_id)
            .expect("sees promoted reset")
            .reset_injector_topology
    );
    sync.mark_injector_synced(reset_drift_gen);
    sync.mark_delivered(reset_drift_gen);

    // 窗口被消费后，再次发生身份变化不得再次晋升为重置。
    let next_identity = vec![virtual_display(0, r"\\.\DISPLAY10", 1920, 1080, true)];
    let non_reset_gen = host
        .try_commit_drifted_displays(rec.session_id, reset_drift_gen, next_identity.clone())
        .expect("second identity change does not reset");
    assert_eq!(host.displays_with_generation_and_reset().1, reset_drift_gen);
    assert!(
        !sync
            .pending_delivery(&host, rec.session_id)
            .expect("no reset after window consumed")
            .reset_injector_topology
    );
    sync.mark_injector_synced(non_reset_gen);
    sync.mark_delivered(non_reset_gen);

    // 4. 已过期的待重置窗口（Duration::ZERO）绝不触发重置。
    host.mark_controlled_topology_reset_pending(Duration::ZERO);
    let after_expired = vec![virtual_display(0, r"\\.\DISPLAY11", 1920, 1080, true)];
    let expired_gen = host
        .try_commit_drifted_displays(rec.session_id, non_reset_gen, after_expired)
        .expect("drift after expired window");
    assert_eq!(host.displays_with_generation_and_reset().1, reset_drift_gen);
    sync.mark_injector_synced(expired_gen);
    sync.mark_delivered(expired_gen);

    // 5. 未确认挂载回滚（rollback_unconfirmed_attachment）成功拆屏时必须原子推进 topology_reset_generation。
    let (restore_active, before_handles) = host
        .display_attach_baseline(rec.session_id)
        .expect("attach baseline");
    host.handle_control_message(
        rec.session_id,
        &ControlMessage::RequestVirtualDisplay {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: true,
        },
        &mut injector,
    )
    .expect("attach unconfirmed virtual display");
    let before_rb_reset_gen = host.displays_with_generation_and_reset().1;
    host.rollback_unconfirmed_attachment(rec.session_id, &before_handles, restore_active.as_ref())
        .expect("rollback unconfirmed attachment");
    let (after_rb_gen, after_rb_reset_gen, _) = host.displays_with_generation_and_reset();
    assert_eq!(after_rb_reset_gen, after_rb_gen);
    assert!(after_rb_reset_gen > before_rb_reset_gen);
}
