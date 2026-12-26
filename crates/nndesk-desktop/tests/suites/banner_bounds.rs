//! @author kongweiguang

use super::{
    banner_client_geometry_params, banner_region_rect, banner_window_rect_params,
    clamp_banner_client_origin,
};

/// 拖动移窗时客户区目标坐标换算窗口矩形须扣除非客户区内缩，
/// 否则圆点落点偏移一个左边框内缩量；无边框时退化为纯缩放换算。
#[test]
fn banner_rect_move_compensates_non_client_inset() {
    // 150% 缩放、左边框内缩 12 物理像素：目标客户区原点 (88, 36)，
    // 窗口原点左移内缩量，客户区恰落 (132, 54) 物理像素 = 逻辑 (88, 36)。
    let (x, y) = banner_window_rect_params(88.0, 36.0, 1.5, (12, 0));
    assert_eq!((x, y), (120, 54));
    assert_eq!(x + 12, 132);
    assert_eq!(banner_window_rect_params(88.0, 36.0, 1.0, (0, 0)), (88, 36));
}

/// 固定窗口区域热区：收起为圆点椭圆包围盒（窗口坐标含内缩、外扩
/// 保抗锯齿），展开为整胶囊包围盒；两态圆点位置不变。四边外扩
/// 3px（右/下 +4 补偿 GDI 区域右、下边缘不包含）：左/上只外扩
/// 1px 时内缩/DPI 取整误差吃光余量，圆点左上半圈被硬裁出锯齿。
#[test]
fn banner_region_rect_collapsed_dot_and_expanded_capsule() {
    // 150% 缩放、内缩 (12,0)：细窄胶囊圆点逻辑 (10,10,16,16) → 物理
    // (27,15)-(51,39)，四边外扩 3px（右/下 +4）。
    assert_eq!(banner_region_rect(false, 1.5, (12, 0)), (24, 12, 55, 43));
    // 展开胶囊逻辑 (0,0,360,36) → 物理 (12,0)-(552,54)，同上外扩。
    assert_eq!(banner_region_rect(true, 1.5, (12, 0)), (9, -3, 556, 58));
    // 100% 无边框：圆点 (10,10)-(26,26) 同上外扩，垂直居中于 36 高胶囊。
    assert_eq!(banner_region_rect(false, 1.0, (0, 0)), (7, 7, 30, 30));
}

/// 客户区几何归一化：实际客户区比细窄胶囊高且偏上时，窗口矩形须
/// 下移并缩高，使客户区精确落到目标原点/尺寸；已达标不重复移窗。
#[test]
fn banner_client_geometry_normalizes_offset_and_height() {
    // 目标客户区 (100,18,360,36)；实际窗口 (92,14)-(468,62)、客户区
    // 原点 (100,14) 高 44（偏上 4、高 8）：窗口下移 4、缩高 8。
    assert_eq!(
        banner_client_geometry_params(
            (100, 18),
            (360, 36),
            (92, 14, 468, 62),
            (360, 44),
            (100, 14)
        ),
        Some((92, 18, 376, 40))
    );
    assert_eq!(
        banner_client_geometry_params(
            (100, 18),
            (360, 36),
            (100, 18, 460, 54),
            (360, 36),
            (100, 18)
        ),
        None
    );
}

/// 整窗可见钳制：贴顶/贴边恢复或拖动时胶囊不被屏幕边缘裁掉。
#[test]
fn banner_client_origin_clamped_fully_visible() {
    assert_eq!(
        clamp_banner_client_origin((100, -10), (360, 36), (0, 0, 1920, 1080)),
        (100, 0)
    );
    assert_eq!(
        clamp_banner_client_origin((1800, 1060), (360, 36), (0, 0, 1920, 1080)),
        (1560, 1044)
    );
}
