//! 仅观看时，把最新的光标热点换算到当前采集的显示器。切屏、切回观看时即使
//! 光标没有移动也要重发。鼠标在别的显示器上移动时只发一次隐藏，不泄露其它屏的位置。

use stream_proto::ControlMessage;
use tokio::sync::watch;

use crate::CursorPositionSender;

type Display = (isize, i32, i32, i32, i32);

fn on_monitor((x, y): (i32, i32), monitor: &Display) -> Option<(u32, u32)> {
    let (_, left, top, right, bottom) = *monitor;
    ((left..right).contains(&x) && (top..bottom).contains(&y)).then(|| (x.abs_diff(left), y.abs_diff(top)))
}

#[derive(Default)]
pub(crate) struct CursorPositions {
    rx: Option<watch::Receiver<Option<(i32, i32)>>>,
    /// None 表示尚未发送，Some(None) 表示已通知隐藏。
    last: Option<Option<(u32, u32)>>,
}

impl CursorPositions {
    pub fn start(&mut self) -> CursorPositionSender {
        let (tx, rx) = watch::channel(None);
        self.rx = Some(rx);
        self.refresh();
        tx
    }

    pub fn refresh(&mut self) {
        self.last = None;
        if let Some(rx) = self.rx.as_mut() {
            rx.mark_changed();
        }
    }

    pub async fn next(&mut self, monitor_index: i32, layout: &[Display]) -> Option<ControlMessage> {
        let rx = self.rx.as_mut()?;
        // 主屏排在首位，-1 跟随主屏。
        let monitor = layout.get(monitor_index.max(0) as usize);
        while rx.changed().await.is_ok() {
            let position = (*rx.borrow_and_update()).and_then(|pt| on_monitor(pt, monitor?));
            if self.last != Some(position) {
                self.last = Some(position);
                return Some(ControlMessage::CursorPosition { monitor_index, position });
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn coalesces_moves_and_resends_on_monitor_or_mode_change() {
        let layout = [(1, 0, 0, 1920, 1080), (2, -1280, -200, 0, 824)];
        let mut positions = CursorPositions::default();
        let tx = positions.start();
        let msg = |monitor_index, position| Some(ControlMessage::CursorPosition { monitor_index, position });
        tx.send_replace(Some((60, 20)));
        tx.send_replace(Some((1919, 1079)));
        assert_eq!(positions.next(-1, &layout).await, msg(-1, Some((1919, 1079))));
        positions.refresh();
        assert_eq!(positions.next(-1, &layout).await, msg(-1, Some((1919, 1079))));
        tx.send_replace(Some((-1280, -200)));
        assert_eq!(positions.next(-1, &layout).await, msg(-1, None));
        positions.refresh();
        assert_eq!(positions.next(1, &layout).await, msg(1, Some((0, 0))));
        tx.send_replace(Some((-1, 823)));
        assert_eq!(positions.next(1, &layout).await, msg(1, Some((1279, 1023))));
        tx.send_replace(Some((0, 823)));
        assert_eq!(positions.next(1, &layout).await, msg(1, None));
        tx.send_replace(Some((-1, 824)));
        drop(tx);
        // 在屏幕外移动没有多余的位置消息。
        assert_eq!(positions.next(1, &layout).await, None);
    }
}
