//! @author kongweiguang

use super::banner_window_rect_params;

/// 客户区目标坐标换算窗口矩形时须扣除非客户区内缩、尺寸加上边框总宽高，
/// 否则展开/缩回每往返一次圆点再漂移一个左边框内缩量。
#[test]
fn banner_rect_compensates_non_client_inset_and_border() {
    // 150% 缩放、左边框内缩 12 物理像素（左右各 12）、底边框 12：
    // 展开目标客户区原点 (88, 36)、尺寸 388×44。
    let (x, y, cx, cy) =
        banner_window_rect_params(88.0, 36.0, Some((388.0, 44.0)), 1.5, (12, 0), (24, 12));
    // 窗口原点左移内缩量，客户区原点恰落 (132, 54) 物理像素 = 逻辑 (88, 36)。
    assert_eq!((x, y), (120, 54));
    assert_eq!(x + 12, 132);
    // 窗口尺寸含边框，客户区恰为 582×66 物理像素 = 逻辑 388×44。
    assert_eq!((cx, cy), (606, 78));
    assert_eq!((cx - 24, cy - 12), (582, 66));

    // 缩回目标客户区原点 (100, 50)、尺寸 16×16：往返后客户区精确回原位，
    // 不因内缩未补偿而累积漂移。
    let (x, y, cx, cy) =
        banner_window_rect_params(100.0, 50.0, Some((16.0, 16.0)), 1.5, (12, 0), (24, 12));
    assert_eq!((x + 12, y), (150, 75));
    assert_eq!((cx - 24, cy - 12), (24, 24));
}

/// 只移动（拖动）时同样扣除内缩，尺寸返回 0 配合 `SWP_NOSIZE`；
/// 无边框时退化为纯逻辑→物理换算。
#[test]
fn banner_rect_move_only_and_borderless() {
    assert_eq!(
        banner_window_rect_params(100.0, 50.0, None, 1.5, (12, 0), (24, 12)),
        (138, 75, 0, 0)
    );
    assert_eq!(
        banner_window_rect_params(88.0, 36.0, Some((388.0, 44.0)), 1.0, (0, 0), (0, 0)),
        (88, 36, 388, 44)
    );
}
