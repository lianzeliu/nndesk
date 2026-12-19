//! 真 Opus 超低延迟编解码（`RestrictedLowDelay` + In-band FEC + 原生 PLC）与
//! `AdaptiveJitterBuffer`（60ms 预缓冲 / 200ms 裁剪 / 5ms 线性交叉淡化防爆音）回归测试。
//!
//! @author kongweiguang
#![cfg(feature = "desktop")]

use std::f32::consts::TAU;

use nndesk_application::AppError;
use nndesk_media::audio::{
    AdaptiveJitterBuffer, DECLICK_CROSSFADE_MS, JitterPacketDecoder, OPUS_AUDIO_FRAME_MS,
    OPUS_FRAME_SAMPLES_PER_CHANNEL, OPUS_MONO_DEFAULT_BITRATE_BPS, OPUS_STEREO_DEFAULT_BITRATE_BPS,
    OpusAudioDecoder, OpusAudioEncoder, STREAM_AUDIO_SAMPLE_RATE,
};
use opus1::Application;

/// 计算浮点样本切片的均方根幅度（RMS）。
fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum_sq / (samples.len() as f64)).sqrt() as f32
}

/// 验证真 Opus 立体声（112kbps）与单声道麦克风（56kbps）在 `RestrictedLowDelay` 10ms 帧长下的
/// 压缩率、In-band FEC 配置与正弦波高保真往返解码。
#[test]
fn true_opus_lowdelay_roundtrip_and_bitrate_budget() {
    let mut stereo_enc =
        OpusAudioEncoder::new_system_stereo().expect("初始化系统立体声 Opus 编码器成功");
    let mut stereo_dec = OpusAudioDecoder::new(2).expect("初始化立体声 Opus 解码器成功");
    assert_eq!(stereo_enc.application(), Application::RestrictedLowDelay);
    assert_eq!(stereo_enc.bitrate_bps(), OPUS_STEREO_DEFAULT_BITRATE_BPS);
    assert!(stereo_enc.is_inband_fec_enabled());
    assert_eq!(OPUS_AUDIO_FRAME_MS, 10);

    let mut mono_enc =
        OpusAudioEncoder::new_microphone_mono().expect("初始化麦克风单声道 Opus 编码器成功");
    let mut mono_dec = OpusAudioDecoder::new(1).expect("初始化单声道 Opus 解码器成功");
    assert_eq!(mono_enc.application(), Application::RestrictedLowDelay);
    assert_eq!(mono_enc.bitrate_bps(), OPUS_MONO_DEFAULT_BITRATE_BPS);
    assert!(mono_enc.is_inband_fec_enabled());

    let mut packet = Vec::new();
    let mut decoded = Vec::new();
    let mut total_stereo_bytes = 0usize;
    let mut last_decoded_rms = 0.0_f32;

    // 连续编码 20 帧（200ms）440Hz / 880Hz 双声道正弦波，验证压缩包远小于旧版 1920B 裸 PCM16。
    for frame_idx in 0..20usize {
        let mut pcm_stereo = Vec::with_capacity(OPUS_FRAME_SAMPLES_PER_CHANNEL * 2);
        let mut pcm_mono = Vec::with_capacity(OPUS_FRAME_SAMPLES_PER_CHANNEL);
        for s in 0..OPUS_FRAME_SAMPLES_PER_CHANNEL {
            let t = ((frame_idx * OPUS_FRAME_SAMPLES_PER_CHANNEL + s) as f32)
                / (STREAM_AUDIO_SAMPLE_RATE as f32);
            let left = (TAU * 440.0 * t).sin() * 0.6;
            let right = (TAU * 880.0 * t).sin() * 0.6;
            pcm_stereo.push(left);
            pcm_stereo.push(right);
            pcm_mono.push(left);
        }

        stereo_enc
            .encode_10ms_frame(&pcm_stereo, &mut packet)
            .expect("立体声 10ms Opus 编码成功");
        assert!(
            !packet.is_empty() && packet.len() < 320,
            "10ms @ 112kbps 立体声真 Opus 包长应远小于旧裸 PCM（实际 {} 字节）",
            packet.len()
        );
        total_stereo_bytes += packet.len();

        let frames_per_ch = stereo_dec
            .decode(&packet, &mut decoded)
            .expect("立体声 Opus 解码成功");
        assert_eq!(frames_per_ch, OPUS_FRAME_SAMPLES_PER_CHANNEL);
        assert_eq!(decoded.len(), OPUS_FRAME_SAMPLES_PER_CHANNEL * 2);
        if frame_idx >= 5 {
            last_decoded_rms = compute_rms(&decoded);
        }

        mono_enc
            .encode_10ms_frame(&pcm_mono, &mut packet)
            .expect("单声道 10ms Opus 编码成功");
        assert!(
            !packet.is_empty() && packet.len() < 180,
            "10ms @ 56kbps 单声道真 Opus 包长应处于紧凑区间（实际 {} 字节）",
            packet.len()
        );
        let mono_frames = mono_dec
            .decode(&packet, &mut decoded)
            .expect("单声道 Opus 解码成功");
        assert_eq!(mono_frames, OPUS_FRAME_SAMPLES_PER_CHANNEL);
    }

    assert!(
        last_decoded_rms > 0.30 && last_decoded_rms < 0.55,
        "Opus 往返解码正弦波 RMS 能量应忠实还原（理论 0.6/sqrt(2)≈0.424，实际 {last_decoded_rms}）"
    );
    assert!(
        total_stereo_bytes < 4_500,
        "200ms 立体声真 Opus 总字节数（{total_stereo_bytes} B）相比裸 PCM（38,400 B）必须降低 85% 以上"
    );
}

/// 验证 Opus 丢包隐藏（PLC）与带内前向纠错（In-band FEC）在丢帧时可生成连续过渡音频而非爆音归零。
#[test]
fn opus_plc_and_inband_fec_conceal_packet_loss_smoothly() {
    let mut enc = OpusAudioEncoder::new_with_application(1, 64_000, Application::Voip, 25)
        .expect("初始化支持 SILK LBRR FEC 的单声道编码器成功");
    let mut dec = OpusAudioDecoder::new(1).expect("初始化解码器成功");

    let mut packets = Vec::with_capacity(12);
    for frame_idx in 0..12usize {
        let pcm: Vec<f32> = (0..OPUS_FRAME_SAMPLES_PER_CHANNEL)
            .map(|i| {
                let t = ((frame_idx * OPUS_FRAME_SAMPLES_PER_CHANNEL + i) as f32) / 48_000.0;
                (TAU * 320.0 * t).sin() * 0.55
            })
            .collect();
        let mut pkt = Vec::new();
        enc.encode_10ms_frame(&pcm, &mut pkt).expect("编码成功");
        packets.push(pkt);
    }

    let mut out = Vec::new();
    for pkt in &packets[..6] {
        dec.decode(pkt, &mut out).expect("前导帧正常解码");
    }
    let last_good_sample = *out.last().expect("存在样本");

    // 模拟第 6 帧丢失，直接调用原生 PLC 合成 480 样本。
    let plc_len = dec
        .decode_plc(OPUS_FRAME_SAMPLES_PER_CHANNEL, &mut out)
        .expect("原生 PLC 合成成功");
    assert_eq!(plc_len, OPUS_FRAME_SAMPLES_PER_CHANNEL);
    let plc_rms = compute_rms(&out);
    assert!(
        plc_rms > 0.15,
        "活跃语音期间单帧丢包 PLC 必须保持连续音高能量而非瞬间静音，实际 RMS={plc_rms}"
    );
    let boundary_jump = (out[0] - last_good_sample).abs();
    assert!(
        boundary_jump < 0.25,
        "Opus 原生 PLC 首样本衔接应平滑无突变，实际跳变={boundary_jump}"
    );

    // 模拟第 8 帧丢失，利用紧邻到达的第 9 帧调用 `decode_fec` 恢复第 8 帧，再正常解码第 9 帧。
    dec.decode(&packets[7], &mut out).expect("解码第 7 帧");
    let fec_len = dec
        .decode_fec(&packets[9], OPUS_FRAME_SAMPLES_PER_CHANNEL, &mut out)
        .expect("调用 decode_fec 恢复第 8 帧成功");
    assert_eq!(fec_len, OPUS_FRAME_SAMPLES_PER_CHANNEL);
    assert!(compute_rms(&out) > 0.10, "FEC/隐藏恢复帧应包含有效语音能量");
    dec.decode(&packets[9], &mut out)
        .expect("随后正常解码第 9 帧成功");
}

/// 确定性测试用直通浮点载荷解码器（将 `f32` 小端字节无损还原，用于精确检验 JitterBuffer 重排与 5ms Declick 波形斜率）。
struct ExactFloatTestDecoder {
    channels: usize,
    last_sample: f32,
}

impl JitterPacketDecoder for ExactFloatTestDecoder {
    fn decode_packet(&mut self, payload: &[u8], out: &mut Vec<f32>) -> Result<(), AppError> {
        out.clear();
        for chunk in payload.as_chunks::<4>().0 {
            let v = f32::from_le_bytes(*chunk);
            self.last_sample = v;
            out.push(v);
        }
        Ok(())
    }

    fn decode_inband_fec(
        &mut self,
        _next_payload: &[u8],
        _frame_samples_per_ch: usize,
        _out: &mut Vec<f32>,
    ) -> Result<bool, AppError> {
        Ok(false)
    }

    fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut Vec<f32>,
    ) -> Result<(), AppError> {
        out.clear();
        out.resize(frame_samples_per_ch * self.channels, self.last_sample);
        Ok(())
    }
}

fn pack_f32_payload(samples: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for &s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    bytes
}

/// 验证 `AdaptiveJitterBuffer`：
/// 1. 60ms 起播预缓冲水位与 `seq` 乱序包重排；
/// 2. 缓冲欠载（Underrun）与恢复起播强制执行 5ms（240 samples @ 48kHz）线性交叉淡入淡出，无任何阶跃；
/// 3. 超过 200ms 水位触发平滑裁剪（Overrun Trim）时同样经过 5ms 线性交叉融合，相邻样本零突变。
#[test]
fn adaptive_jitter_buffer_reorders_and_enforces_5ms_declick_on_underrun_and_overrun() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    assert_eq!(
        jb.declick_fade_frames(),
        240,
        "48kHz 下 5ms Declick 窗口必须严格等于 240 样本"
    );
    assert_eq!(DECLICK_CROSSFADE_MS, 5);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };

    // 构造恒定高电平 `0.80` 测试帧（最容易暴露起播、欠载归零或硬裁剪瞬间的垂直阶跃！）。
    let dc_high = pack_f32_payload(&vec![0.80_f32; 480]);

    // 1. 仅推入 1 帧（10ms < 60ms 预缓冲水位），此时 pop 应保持预缓冲静音，不提前抢播。
    jb.push_packet(101, 10, &dc_high, &mut dec)
        .expect("推入乱序包 101");
    let mut out_10ms = vec![0.0_f32; 480];
    jb.pop_samples(&mut out_10ms, &mut dec).expect("预缓冲读取");
    assert!(
        out_10ms.iter().all(|&x| x == 0.0),
        "未满 60ms 预缓冲且缺失首包 100 时不应提前起播"
    );

    // 补齐乱序早包 100 及后续 102..106（现合计 60ms = 2880 样本达到起播水位）。
    jb.push_packet(100, 10, &dc_high, &mut dec)
        .expect("补齐包 100");
    for seq in 102..106u32 {
        jb.push_packet(seq, 10, &dc_high, &mut dec)
            .expect("推入后续包");
    }
    assert!(jb.stats().reordered_packets >= 1);

    // 2. 起播读取 60ms + 额外断流欠载读取 30ms（覆盖起播淡入 -> 稳态 0.80 -> PLC -> 5ms 欠载线性衰减至 0.0）。
    let mut stream_out = vec![0.0_f32; 480 * 10];
    jb.pop_samples(&mut stream_out, &mut dec)
        .expect("读取起播至欠载全过程");

    // 校验起播首帧绝非瞬间跳到 0.80，而是在 240 样本（5ms）内按 0.80/240 步长线性上升。
    assert!(
        stream_out[0] > 0.0 && stream_out[0] < 0.01,
        "起播第 0 样本必须从 0 线性斜坡起步，实际 {}",
        stream_out[0]
    );
    assert!(
        (stream_out[239] - 0.80).abs() < 1e-4,
        "起播满 240 样本（5ms）后精确到达 0.80，实际 {}",
        stream_out[239]
    );
    assert!(
        jb.stats().underrun_events >= 1,
        "断流排空后应记录欠载事件并触发 5ms 线性衰减"
    );
    assert_eq!(
        *stream_out.last().unwrap(),
        0.0,
        "欠载 5ms 衰减结束后应收敛为精确 0.0"
    );

    // 核心防爆音不变量断言：从起播 0.0 -> 0.80 再断流欠载回到 0.0 的全程样本中，
    // 任意相邻样本差值必须严格受限于 5ms 斜率（`0.80 / 240 ≈ 0.00333`），绝不允许出现 > 0.02 的爆音阶跃！
    let max_underrun_step = stream_out
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_underrun_step < 0.01,
        "起播与欠载边界最大相邻样本阶跃必须 < 0.01（实测 {max_underrun_step}），彻底杜绝爆音"
    );

    // 3. 验证 > 200ms 水位裁剪（Overrun Trim）的 5ms 线性交叉淡化：
    // 先推入 10 帧 `+0.75`（100ms），再连续推入 12 帧 `-0.75`（累计 220ms > 200ms 触发裁剪），
    // 若硬 `drain` 会直接产生 `|+0.75 - (-0.75)| = 1.50` 的巨幅极性反转爆音；
    // 启用 5ms Crossfade 后，极性反转被平摊到 240 样本（每步约 `1.50 / 241 ≈ 0.0062`）！
    let pos_payload = pack_f32_payload(&vec![0.75_f32; 480]);
    let neg_payload = pack_f32_payload(&vec![-0.75_f32; 480]);
    for seq in 200..210u32 {
        jb.push_packet(seq, 10, &pos_payload, &mut dec).unwrap();
    }
    for seq in 210..222u32 {
        jb.push_packet(seq, 10, &neg_payload, &mut dec).unwrap();
    }
    assert!(
        jb.stats().overrun_trim_events >= 1,
        "积压 220ms 超过 200ms 水位时必须触发平滑裁剪"
    );

    let mut trimmed_out = vec![0.0_f32; 480 * 4];
    jb.pop_samples(&mut trimmed_out, &mut dec)
        .expect("读取裁剪后音频");
    let max_trim_step = trimmed_out
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_trim_step < 0.02,
        "200ms 水位裁剪边界必须经 5ms (240 samples) 线性交叉融合，严禁出现 1.50 硬切阶跃（实测最大步进 {max_trim_step}）"
    );
}

/// 验证时钟漂移微调：消费端声卡比发送端慢/快约 2000ppm（每 10ms 包少/多消费
/// 1 帧）时，水位应收敛在目标附近而非单调涨满裁剪或排空欠载。
/// 无补偿时 3000 包（30 秒）会累积 3000 帧（62.5ms）偏差，必然触发裁剪或欠载。
#[test]
fn jitter_buffer_drift_compensation_absorbs_clock_skew() {
    let payload = pack_f32_payload(&vec![0.5_f32; 480]);
    for pop_frames in [479usize, 481] {
        let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
        let mut dec = ExactFloatTestDecoder {
            channels: 1,
            last_sample: 0.0,
        };
        let mut seq = 1u32;
        // 先攒满 60ms 预缓冲并起播。
        for _ in 0..6 {
            jb.push_packet(seq, 10, &payload, &mut dec).unwrap();
            seq += 1;
        }
        let mut out = vec![0.0_f32; pop_frames];
        jb.pop_samples(&mut out, &mut dec).unwrap();
        for _ in 0..3000 {
            jb.push_packet(seq, 10, &payload, &mut dec).unwrap();
            seq += 1;
            jb.pop_samples(&mut out, &mut dec).unwrap();
        }
        let buffered_ms = jb.buffered_pcm_frames() * 1000 / 48_000;
        assert!(
            (20..=110).contains(&buffered_ms),
            "pop={pop_frames} 时水位应收敛在目标附近，实际 {buffered_ms}ms"
        );
        assert_eq!(
            jb.stats().underrun_events,
            0,
            "pop={pop_frames} 时漂移补偿应避免欠载"
        );
        assert_eq!(
            jb.stats().overrun_trim_events,
            0,
            "pop={pop_frames} 时漂移补偿应避免水位裁剪"
        );
        assert_ne!(
            jb.stats().drift_adjust_ppm,
            0,
            "pop={pop_frames} 时应处于持续微调状态"
        );
    }
}

/// 验证欠载后快速恢复：首次起播需 60ms，断流欠载后只需 30ms 即可恢复出声，
/// 避免源端静音停发/短时停顿被放大成 60ms 以上可闻空洞。
#[test]
fn jitter_buffer_resumes_after_underrun_with_30ms() {
    let payload = pack_f32_payload(&vec![0.5_f32; 480]);
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    for seq in 1..=6u32 {
        jb.push_packet(seq, 10, &payload, &mut dec).unwrap();
    }
    // 读空 60ms + PLC + 欠载衰减，进入断流态。
    let mut out = vec![0.0_f32; 480 * 12];
    jb.pop_samples(&mut out, &mut dec).unwrap();
    assert!(jb.stats().underrun_events >= 1);

    // 恢复供包仅 30ms（3 包）即应恢复出声（尾部样本非零）。
    for seq in 100..=102u32 {
        jb.push_packet(seq, 10, &payload, &mut dec).unwrap();
    }
    let mut out2 = vec![0.0_f32; 480];
    jb.pop_samples(&mut out2, &mut dec).unwrap();
    assert!(
        out2.iter().any(|&x| x > 0.1),
        "欠载后攒满 30ms 应恢复出声，实际最大值 {}",
        out2.iter().copied().fold(0.0_f32, f32::max)
    );
}

/// 验证大缺口跳过：序号跳变 100 包（静音期停发/静音期间跳过解码）时直接对齐
/// 最早到达包，不一次性生成上百帧 PLC 阻塞播放锁，也不把真实音频挤入裁剪区。
#[test]
fn jitter_buffer_skips_huge_gap_without_plc_burst() {
    let payload = pack_f32_payload(&vec![0.5_f32; 480]);
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    for seq in 1..=6u32 {
        jb.push_packet(seq, 10, &payload, &mut dec).unwrap();
    }
    let mut out = vec![0.0_f32; 480];
    jb.pop_samples(&mut out, &mut dec).unwrap();
    let plc_before = jb.stats().plc_concealed_frames;

    // 序号从 7 跳到 107 起连续供包 20 包（超过乱序窗口，旧实现会逐包 PLC 追赶）。
    for seq in 107..=126u32 {
        jb.push_packet(seq, 10, &payload, &mut dec).unwrap();
    }
    assert!(
        jb.stats().gap_skipped_packets >= 100,
        "大缺口应被计数跳过，实际 {}",
        jb.stats().gap_skipped_packets
    );
    assert!(
        jb.stats().plc_concealed_frames - plc_before <= 16,
        "大缺口不得生成 PLC 爆发，实际新增 {} 帧",
        jb.stats().plc_concealed_frames - plc_before
    );
    // 真实音频应已解码入队可正常播放。
    let mut out2 = vec![0.0_f32; 480];
    jb.pop_samples(&mut out2, &mut dec).unwrap();
    assert!(out2.iter().any(|&x| x > 0.1), "跳过缺口后真实音频应可播放");
}

/// 构造全局相位连续的 1kHz 正弦包（第 `packet_index` 个 10ms 包，单声道），
/// 用于检验变速/裁剪全程波形相邻样本步进不出现爆音阶跃。
fn sine_packet(packet_index: u64) -> Vec<u8> {
    let samples: Vec<f32> = (0..480u64)
        .map(|i| {
            let n = packet_index * 480 + i;
            (2.0 * std::f32::consts::PI * 1000.0 * n as f32 / 48_000.0).sin() * 0.8
        })
        .collect();
    pack_f32_payload(&samples)
}

/// 验证周期性爆音根因修复：采集静音补帧突发（每 5 秒一次多投 4 包=+40ms，
/// 等效 +0.8% 过量生产）下，扩展漂移变速（上限渐进放宽到 1%）应在数秒内排空
/// 突发水位，全程零裁剪拼接、零欠载，且正弦波形无阶跃。
/// 旧版漂移上限 0.25% 排不掉 0.8% 过量，水位阶梯爬到 200ms 后整段裁 110ms 拼接爆音。
#[test]
fn jitter_buffer_absorbs_silence_fill_bursts_without_trim_splice() {
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let mut seq = 1u32;
    let mut pkt_idx = 0u64;
    for _ in 0..6 {
        jb.push_packet(seq, 10, &sine_packet(pkt_idx), &mut dec)
            .unwrap();
        seq += 1;
        pkt_idx += 1;
    }
    let mut out = vec![0.0_f32; 480];
    let mut max_step = 0.0_f32;
    let mut prev = 0.0_f32;
    // 模拟 60 秒：每 10ms 正常一包一读，每 5 秒额外突发 4 包。
    for tick in 0..6000u64 {
        if tick > 0 && tick % 500 == 0 {
            for _ in 0..4 {
                jb.push_packet(seq, 10, &sine_packet(pkt_idx), &mut dec)
                    .unwrap();
                seq += 1;
                pkt_idx += 1;
            }
        }
        jb.push_packet(seq, 10, &sine_packet(pkt_idx), &mut dec)
            .unwrap();
        seq += 1;
        pkt_idx += 1;
        jb.pop_samples(&mut out, &mut dec).unwrap();
        for &x in &out {
            max_step = max_step.max((x - prev).abs());
            prev = x;
        }
    }
    assert_eq!(
        jb.stats().overrun_trim_events,
        0,
        "突发水位应由扩展漂移变速排空，不得触发裁剪拼接"
    );
    assert_eq!(jb.stats().underrun_events, 0, "突发吸收过程不得欠载");
    let buffered_ms = jb.buffered_pcm_frames() * 1000 / 48_000;
    assert!(
        buffered_ms < 200,
        "水位应被压在裁剪线以下，实际 {buffered_ms}ms"
    );
    // 1kHz/0.8 幅正弦理论最大步进约 0.105，变速插值后放宽 1.5 倍仍远小于爆音阶跃。
    assert!(
        max_step < 0.16,
        "全程波形不得出现拼接阶跃，实测最大步进 {max_step}"
    );
}

/// 验证播放中裁剪渐进限量：积压冲过 200ms 时单次至多丢 20ms 且冷却期内不连裁，
/// 而非旧版一次裁掉约 110ms；消费满冷却时长后才允许下一次小裁剪。
#[test]
fn jitter_buffer_trim_is_gradual_with_cooldown_while_playing() {
    let payload = pack_f32_payload(&vec![0.5_f32; 480]);
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let mut seq = 1u32;
    for _ in 0..6 {
        jb.push_packet(seq, 10, &payload, &mut dec).unwrap();
        seq += 1;
    }
    let mut out = vec![0.0_f32; 480];
    jb.pop_samples(&mut out, &mut dec).unwrap(); // 起播
    // 不消费地灌入 300ms 积压，水位冲过 200ms 裁剪线。
    for _ in 0..30 {
        jb.push_packet(seq, 10, &payload, &mut dec).unwrap();
        seq += 1;
    }
    assert_eq!(
        jb.stats().overrun_trim_events,
        1,
        "冷却期内只允许一次裁剪，不得逐包连裁"
    );
    assert!(
        jb.stats().overrun_trim_dropped_frames <= 960,
        "播放中单次裁剪至多丢 20ms（960 帧），实际 {} 帧",
        jb.stats().overrun_trim_dropped_frames
    );
    // 消费 300ms（超过 250ms 冷却）后再推包，允许第二次小裁剪。
    let mut big_out = vec![0.0_f32; 480 * 30];
    jb.pop_samples(&mut big_out, &mut dec).unwrap();
    for _ in 0..30 {
        jb.push_packet(seq, 10, &payload, &mut dec).unwrap();
        seq += 1;
    }
    assert_eq!(
        jb.stats().overrun_trim_events,
        2,
        "冷却期满后应允许下一次渐进裁剪"
    );
    assert!(
        jb.stats().overrun_trim_dropped_frames <= 1920,
        "两次裁剪累计至多丢 40ms，实际 {} 帧",
        jb.stats().overrun_trim_dropped_frames
    );
}

/// 验证漂移调整平滑化：水位突跳后调整量以斜坡渐进（首回调变化受限），
/// 持续大幅偏离时上限可突破基础 2500ppm 扩展排空，而非阶跃到目标值。
#[test]
fn jitter_buffer_drift_adjustment_ramps_and_extends() {
    let payload = pack_f32_payload(&vec![0.5_f32; 480]);
    let mut jb = AdaptiveJitterBuffer::new(48_000, 1);
    let mut dec = ExactFloatTestDecoder {
        channels: 1,
        last_sample: 0.0,
    };
    let mut seq = 1u32;
    for _ in 0..6 {
        jb.push_packet(seq, 10, &payload, &mut dec).unwrap();
        seq += 1;
    }
    let mut out = vec![0.0_f32; 480];
    jb.pop_samples(&mut out, &mut dec).unwrap(); // 起播，水位约 50ms
    // 突发灌入 100ms，水位跳到约 150ms（偏离约 +90ms）。
    for _ in 0..10 {
        jb.push_packet(seq, 10, &payload, &mut dec).unwrap();
        seq += 1;
    }
    jb.push_packet(seq, 10, &payload, &mut dec).unwrap();
    seq += 1;
    jb.pop_samples(&mut out, &mut dec).unwrap();
    assert!(
        jb.stats().drift_adjust_ppm.abs() <= 200,
        "水位突跳后首回调调整量必须斜坡受限（≤200ppm），实际 {}ppm",
        jb.stats().drift_adjust_ppm
    );
    // 持续正常供包消费 5 秒，调整量应渐进突破基础上限 2500ppm 排空高水位。
    let mut max_ppm = 0i32;
    for _ in 0..500 {
        jb.push_packet(seq, 10, &payload, &mut dec).unwrap();
        seq += 1;
        jb.pop_samples(&mut out, &mut dec).unwrap();
        max_ppm = max_ppm.max(jb.stats().drift_adjust_ppm);
    }
    assert!(
        max_ppm > 2500,
        "持续大幅偏离时漂移上限应扩展突破 2500ppm，实际峰值 {max_ppm}ppm"
    );
    assert_eq!(
        jb.stats().overrun_trim_events,
        0,
        "扩展漂移排空应避免触发裁剪"
    );
}
