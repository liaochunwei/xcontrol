//! 边缘穿越与双向边缘回切的纯几何计算函数（docs/03 §5）。

use xcontrol_proto::input::ScreenEdge;

#[allow(unused_imports)]
use super::Session;

/// 对侧边（11-20 EdgeCrossing 滑出边 → EnterScreen 进入边转换用；
/// 与 layout::opposite_edge 同语义，session 私有内联避免改上游可见性）。
pub(super) const fn opposite_edge(edge: ScreenEdge) -> ScreenEdge {
    match edge {
        ScreenEdge::Left => ScreenEdge::Right,
        ScreenEdge::Right => ScreenEdge::Left,
        ScreenEdge::Top => ScreenEdge::Bottom,
        ScreenEdge::Bottom => ScreenEdge::Top,
    }
}

/// `EnterScreen` 到达点的**内缩死区**（11-20 两机实测回弹修复）：落点若恰好
/// 压在边上（0.0/1.0），从机侧任一微小回移立刻反向触发切换（边界抖动）。
/// 进入落点从边内缩 5%——docs/03 §5 死区语义的落点侧收口。
///
/// **与回切落点死区分离（11-22 两轮实测裁定）**：切入落点与回切落点消费面
/// 不同（被控端 EnterScreen warp vs 主控端释放 warp），语义不共享。
/// **1% → 0.5%（11-22 第三轮回调）**：切入贴缘衔接与回切落点对称；原 5% 的
/// 防弹回职责已由回切免疫窗（`RETURN_IMMUNITY_MS`，按时间 800ms）承接——切入
/// 惯性在免疫窗内自然消散，死区本身不再承担防弹回，贴缘安全。0.5% = mac
/// 逻辑宽轴 7.5pt（1512）/ Linux 实机 4K 宽轴 19px（3840，docs/03 §5 KDE
/// 触发角适配节），距容差带（±1 逻辑点）仍有 7.5 倍余量（mac），不触碰
/// 传感器判定面。
pub(super) const EDGE_ENTRY_INSET: f32 = 0.005;

/// 回切落点的**贴缘内缩**（11-22 用户实测：回切落点要求贴缘衔接，5% 感知
/// "离边缘太远"）：主控面向受控屏的那条边内侧内缩——防弹回的真实防线是边缘传感
/// 器容差带（±1 逻辑点）+ 切换防抖 + 回切免疫窗（`RETURN_IMMUNITY_MS`）。
/// **1% → 0.5%（11-22 第三轮）**：与切入落点死区同源减半（感知 ~0.5cm），
/// mac 7.5pt 仍 7.5 倍于容差带，安全余量保持。
///
/// 11-24 起公开：主控侧的回切落点补偿（app 层把回切行程加到落点上，docs/03 §5
/// 回切第 3 条）夹回屏内时以**同一内缩量**作四周留白——补偿后的落点不得落到
/// 别条边的容差带或角落区里。内缩量只此一处定义，执行层不另写比例。
pub const EDGE_RETURN_INSET: f32 = 0.005;

/// `EnterScreen` 到达点：边上坐标内缩 [`EDGE_ENTRY_INSET`]（Left/Right → x 固定，
/// y=ratio；Top/Bottom 对称）。
pub(super) const fn edge_point(edge: ScreenEdge, ratio: f32) -> (f32, f32) {
    let inset = EDGE_ENTRY_INSET;
    match edge {
        ScreenEdge::Left => (inset, ratio),
        ScreenEdge::Right => (1.0 - inset, ratio),
        ScreenEdge::Top => (ratio, inset),
        ScreenEdge::Bottom => (ratio, 1.0 - inset),
    }
}

/// 本地命令的 ratio 清洗：非有限 → 0.0，越界 → clamp [0,1]。
pub(super) fn sanitize_ratio(ratio: f32) -> f32 {
    if ratio.is_finite() {
        ratio.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// 受控屏外侧边极值判定（双向边缘回切触发条件之一，docs/03 §5）：回报坐标
/// 是否落在 `outer` 边的极值端点。对端回报为容差带收敛值（边缘驻留恰 0.0/1.0，
/// docs/02 §4.2 kind 0x04 反向语义修订）——精确比较即采样语义，与
/// [`crate::layout::edge_crossing`] 的 `≤0`/`≥1` 触边同款。
pub(super) const fn at_outer_extreme(outer: ScreenEdge, x: f32, y: f32) -> bool {
    match outer {
        ScreenEdge::Left => x <= 0.0,
        ScreenEdge::Right => x >= 1.0,
        ScreenEdge::Top => y <= 0.0,
        ScreenEdge::Bottom => y >= 1.0,
    }
}

/// 受控屏回报单轴的**端点之外行程**（11-24 回切行程补偿，纯函数；docs/02 §4.2
/// 「反向回报取值范围扩展到端点之外」）：`v < 0` → `v`（推出左/上边界的行程，
/// 负值）；`v > 1` → `v − 1`（推出右/下边界的行程，正值）；`[0, 1]` 内 → 0
/// （无越界——含被控端不度量行程时的端点值回报 0.0/1.0）。单位 = 控制方转发的
/// `MouseMoveRel` delta 单位，符号与屏幕坐标轴同向，两轴分量可直接相加到落点上。
/// 非有限值由调用方先行拒绝（[`Session::edge_return_actions`]），本函数不另设防。
pub(super) fn beyond_edge(v: f32) -> f32 {
    if v < 0.0 {
        v
    } else if v > 1.0 {
        v - 1.0
    } else {
        0.0
    }
}

/// 角落区判定（11-22 第三轮角落排除，docs/03 §5；11-24 由"正交轴恰为端点"
/// 改为 5% 角落区）：外侧边极值命中时，**正交轴**回报落在角落带
/// （[`crate::layout::in_corner_band`]——与切入侧
/// [`crate::layout::edge_crossing`] 共用同一比例 [`crate::layout::CORNER_RATIO`]，
/// 判定处不另写比例）→ 光标在屏角的角落区内贴边。角落留给系统热区（KDE 触发
/// 角专用，边缘=切换），角落驻留不回切。垂直外侧边（Left/Right）看沿边坐标 y，
/// 水平外侧边（Top/Bottom）看 x；非有限值已由调用方先行拒绝。
pub(super) const fn orthogonal_in_corner_band(outer: ScreenEdge, x: f32, y: f32) -> bool {
    match outer {
        ScreenEdge::Left | ScreenEdge::Right => crate::layout::in_corner_band(y),
        ScreenEdge::Top | ScreenEdge::Bottom => crate::layout::in_corner_band(x),
    }
}

/// 相对移动是否朝 `outer` 边方向（同向武装判定）：归一化坐标 y 向下（Top =
/// y 减小侧），与捕获层 delta 轴向一致（mac 正 delta = 右/下）。
pub(super) const fn is_outward(outer: ScreenEdge, dx: f32, dy: f32) -> bool {
    match outer {
        ScreenEdge::Left => dx < 0.0,
        ScreenEdge::Right => dx > 0.0,
        ScreenEdge::Top => dy < 0.0,
        ScreenEdge::Bottom => dy > 0.0,
    }
}
