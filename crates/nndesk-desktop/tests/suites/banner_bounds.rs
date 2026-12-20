//! @author kongweiguang

use super::{banner_region_rect, banner_window_rect_params};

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
/// 1px 保抗锯齿），展开为整胶囊包围盒；两态圆点位置不变。
#[test]
fn banner_region_rect_collapsed_dot_and_expanded_capsule() {
    // 150% 缩放、内缩 (12,0)：圆点逻辑 (12,14,16,16) → 物理
    // (30,21)-(54,45)，外扩 1px。
    assert_eq!(banner_region_rect(false, 1.5, (12, 0)), (29, 20, 55, 46));
    // 展开胶囊逻辑 (0,0,388,44) → 物理 (12,0)-(594,66)，外扩 1px。
    assert_eq!(banner_region_rect(true, 1.5, (12, 0)), (11, -1, 595, 67));
    // 100% 无边框：圆点 (12,14)-(28,30) 外扩 1px。
    assert_eq!(banner_region_rect(false, 1.0, (0, 0)), (11, 13, 29, 31));
}
