//! 被控端采集节奏与 Opus DTX 回归测试：
//! - 静音补帧带迟滞，正常包周期（哪怕大于 10ms 帧长）内永不把静音拼进真实音频；
//! - 真静音时连续补帧保持时间线速率，线程长停滞后有界追赶并重新对齐；
//! - 设备位置间隙补帧扣除静音补帧已覆盖部分，严禁双重补帧拉长时间线；
//! - 系统音频编码器 DTX 关闭（安静段不被压成 1 字节 PLC 包），麦克风保留 DTX。
//!
//! @author kongweiguang

use std::time::Duration;

use nndesk_media::audio::{
    DevicePositionTracker, OPUS_FRAME_SAMPLES_PER_CHANNEL, OpusAudioEncoder, SilenceFillPlanner,
    position_gap_fill_frames, silence_fill_min_gap,
};

/// 验证判定间隙推导：默认周期取 40ms 下限，大周期设备按 2×周期+一帧放大并钳位。
#[test]
fn silence_fill_min_gap_scales_with_device_period() {
    assert_eq!(silence_fill_min_gap(None, 20), Duration::from_millis(60));
    assert_eq!(
        silence_fill_min_gap(Some(10), 20),
        Duration::from_millis(60)
    );
    assert_eq!(
        silence_fill_min_gap(Some(20), 20),
        Duration::from_millis(60)
    );
    assert_eq!(
        silence_fill_min_gap(Some(30), 20),
        Duration::from_millis(80)
    );
    assert_eq!(
        silence_fill_min_gap(Some(500), 20),
        Duration::from_millis(120)
    );
}

/// 验证核心不变量：包周期 20ms（大于 10ms 帧长）时持续播放永不触发静音补帧。
/// 旧版以一帧为阈值会在每个周期拼入静音、产出超实时并挤爆队列丢真实帧。
#[test]
fn silence_fill_never_triggers_within_normal_packet_period() {
    let mut planner = SilenceFillPlanner::new(Duration::from_millis(10), Duration::from_millis(50));
    // 模拟 20ms 周期设备连续播放 5 秒：每周期先经历 10ms、20ms 两次无包检查。
    for _ in 0..250 {
        assert_eq!(planner.plan(Duration::from_millis(10)).frames, 0);
        assert_eq!(planner.plan(Duration::from_millis(20)).frames, 0);
        planner.on_captured_packet();
    }
    assert!(!planner.is_filling());
}

/// 验证真静音补帧：跨过判定间隙后补齐已流逝帧数，之后按帧长连续补，
/// 真实包到达后退出补帧状态且须重新跨过间隙才再补。
#[test]
fn silence_fill_starts_after_min_gap_and_continues_per_frame() {
    let mut planner = SilenceFillPlanner::new(Duration::from_millis(10), Duration::from_millis(40));
    assert_eq!(planner.plan(Duration::from_millis(39)).frames, 0);
    // 持续无包 45ms：补 4 帧，活动时刻推进 40ms。
    let plan = planner.plan(Duration::from_millis(45));
    assert_eq!(plan.frames, 4);
    assert!(!plan.resync_clock);
    assert!(planner.is_filling());
    // 此后距活动时刻 15ms（已补帧对应的时刻 +10ms 等待）：连续补 1 帧而非等满间隙。
    assert_eq!(planner.plan(Duration::from_millis(15)).frames, 1);
    assert_eq!(planner.plan(Duration::from_millis(10)).frames, 1);
    // 真实包到达：退出补帧，短暂无包不再补。
    planner.on_captured_packet();
    assert!(!planner.is_filling());
    assert_eq!(planner.plan(Duration::from_millis(30)).frames, 0);
}

/// 验证线程长停滞后补帧有界追赶并要求重新对齐时钟，不向队列倾泻静音突发。
#[test]
fn silence_fill_catchup_is_capped_with_clock_resync() {
    let mut planner = SilenceFillPlanner::new(Duration::from_millis(10), Duration::from_millis(40));
    let plan = planner.plan(Duration::from_millis(500));
    assert_eq!(plan.frames, 4);
    assert!(plan.resync_clock);
}

/// 验证设备位置跟踪：连续流无间隙、覆盖丢帧报间隙、位置恒 0 与回退不误报。
#[test]
fn device_position_tracker_reports_only_real_gaps() {
    let mut tracker = DevicePositionTracker::new();
    assert_eq!(tracker.observe(0, 480), 0, "首包只建立基线");
    assert_eq!(tracker.observe(480, 480), 0, "严丝合缝无间隙");
    assert_eq!(tracker.observe(1440, 480), 480, "缺失一包报 480 帧间隙");
    assert_eq!(tracker.observe(1920, 480), 0);
    assert_eq!(tracker.observe(0, 480), 0, "驱动恒报 0 不误报间隙");
    assert_eq!(tracker.observe(2400, 480), 0, "恒 0 观测不得污染基线");
    assert_eq!(tracker.observe(100, 480), 0, "位置回退只重建基线");
    assert_eq!(tracker.observe(580, 480), 0);
}

/// 验证位置间隙补帧扣除静音补帧已覆盖部分并钳位上限，杜绝双重补帧。
#[test]
fn position_gap_fill_dedupes_silence_fill_and_clamps() {
    assert_eq!(position_gap_fill_frames(4800, 0, 4800), 4800);
    assert_eq!(position_gap_fill_frames(4800, 1920, 4800), 2880);
    assert_eq!(position_gap_fill_frames(1920, 4800, 4800), 0);
    assert_eq!(position_gap_fill_frames(48_000, 0, 4800), 4800);
}

/// 验证系统音频编码器关闭 DTX：持续静音 500ms 后每帧仍为正常编码包（>1 字节），
/// 不被压成解码端只能 PLC 隐藏的 1 字节 DTX 包；麦克风编码器保留 DTX。
#[test]
fn system_encoder_disables_dtx_while_microphone_keeps_it() {
    let mut system = OpusAudioEncoder::new_system_stereo().expect("初始化系统立体声编码器");
    assert!(!system.is_dtx_enabled(), "系统音频严禁开启 DTX");
    let silence = vec![0.0_f32; OPUS_FRAME_SAMPLES_PER_CHANNEL * 4];
    let mut packet = Vec::new();
    for frame_idx in 0..50 {
        system
            .encode_20ms_frame(&silence, &mut packet)
            .expect("静音帧编码成功");
        assert!(
            packet.len() > 1,
            "第 {frame_idx} 帧静音被 DTX 压成 {} 字节包",
            packet.len()
        );
    }

    let microphone = OpusAudioEncoder::new_microphone_mono().expect("初始化麦克风编码器");
    assert!(microphone.is_dtx_enabled(), "麦克风语音保留 DTX");
}

/// 验证音频启动重试退避：首次失败短退避快速恢复、逐次翻倍且有上限，
/// 避免旧固定 2s 退避叠加两次失败造成 5~6s 无声。
#[test]
fn audio_startup_retry_backoff_is_short_and_capped() {
    use nndesk_media::audio::audio_startup_retry_backoff;
    assert_eq!(audio_startup_retry_backoff(0), Duration::from_millis(150));
    assert_eq!(audio_startup_retry_backoff(1), Duration::from_millis(150));
    assert_eq!(audio_startup_retry_backoff(2), Duration::from_millis(300));
    assert_eq!(audio_startup_retry_backoff(3), Duration::from_millis(600));
    assert_eq!(audio_startup_retry_backoff(4), Duration::from_millis(1_000));
    assert_eq!(
        audio_startup_retry_backoff(100),
        Duration::from_millis(1_000)
    );
}
