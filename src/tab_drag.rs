//! A press remains a normal click until it moves beyond the drag threshold.
//! Tabs use an insertion boundary. Panes swap positions within one visible layout.
use super::*;

pub(super) const SCROLL_TIMER: usize = 6;
const DRAG_DISTANCE: i32 = 5;

#[derive(Clone, Copy)]
pub(super) struct Drag {
    pub(super) pane: bool,
    pub(super) source: usize,
    pub(super) moving: bool,
    // Tab insertion boundary or a distinct pane slot under the pointer.
    pub(super) target: Option<usize>,
    origin: (i32, i32),
    pointer: (i32, i32),
    original_first: usize,
    scroll: i32,
}

fn destination(source: usize, boundary: usize, count: usize) -> Option<usize> {
    if source >= count || boundary > count {
        return None;
    }
    let to = boundary - usize::from(boundary > source);
    (source != to).then_some(to)
}

// Use a separate hit ID so zoom, edit and toolbar clicks never start drags.
pub(super) const TITLE: i32 = 14;
pub(super) fn title_slot(cmd: i32) -> Option<usize> {
    if (2000..2400).contains(&cmd) && cmd % 100 == TITLE {
        Some(((cmd - 2000) / 100) as usize)
    } else {
        None
    }
}

fn swap_slots(tab: &mut Tab, source: usize, target: usize) -> bool {
    if source == target
        || source >= tab.layout
        || target >= tab.layout
        || (tab.panes[source].script.is_empty() && tab.panes[target].script.is_empty())
    {
        return false;
    }
    // Move the entire record. Session state and dependencies refer to the
    // stable pane ID, so no running job needs to be reattached or restarted.
    tab.panes.swap(source, target);
    true
}

impl App {
    pub(super) fn can_swap(&self) -> bool {
        self.zoom.is_none() && self.tab().layout > 1
    }
    pub(super) unsafe fn press_drag(&mut self, cmd: i32, x: i32, y: i32) {
        let (pane, source) = if let Some(slot) = title_slot(cmd) {
            if !self.can_swap() || slot >= self.tab().layout {
                return;
            }
            (true, slot)
        } else if cmd >= TAB_CMD {
            let slot = (cmd - TAB_CMD) as usize;
            if self.cfg.tabs.len() < 2 || slot >= self.cfg.tabs.len() {
                return;
            }
            (false, slot)
        } else {
            return;
        };
        SetCapture(self.window);
        if GetCapture() != self.window {
            return;
        }
        self.drag = Some(Drag {
            pane,
            source,
            origin: (x, y),
            pointer: (x, y),
            original_first: self.tab_start,
            moving: false,
            target: None,
            scroll: 0,
        });
    }

    pub(super) unsafe fn drag_to(&mut self, x: i32, y: i32) {
        let Some(mut drag) = self.drag else { return };
        let started = !drag.moving;
        if started {
            if (drag.origin.0 - x).abs().max((drag.origin.1 - y).abs()) < DRAG_DISTANCE {
                return;
            }
            self.press = 0;
            drag.moving = true;
            self.hot = 0;
            if let Some(tips) = &self.tips {
                tips.pop();
            }
        }
        if drag.pane {
            let tab = self.tab();
            let target = (0..tab.layout).find(|&i| {
                i != drag.source
                    && self.geometry(i).has(x, y)
                    && !(tab.panes[drag.source].script.is_empty() && tab.panes[i].script.is_empty())
            });
            let redraw = started || drag.target != target;
            drag.target = target;
            self.drag = Some(drag);
            SetCursor(LoadCursorW(
                null_mut(),
                if target.is_some() {
                    IDC_SIZEALL
                } else {
                    IDC_NO
                },
            ));
            if redraw {
                self.repaint();
            }
            return;
        }
        drag.pointer = (x, y);
        let (target, scroll) =
            layout::drag_target(self.width, self.cfg.tabs.len(), self.tab_start, x, y);
        if scroll != drag.scroll {
            if scroll == 0 {
                KillTimer(self.window, SCROLL_TIMER);
            } else {
                SetTimer(self.window, SCROLL_TIMER, 260, None);
            }
            drag.scroll = scroll;
        }
        let redraw = started || drag.target != target;
        drag.target = target;
        self.drag = Some(drag);
        SetCursor(LoadCursorW(
            null_mut(),
            if target.is_some() { IDC_SIZEWE } else { IDC_NO },
        ));
        if redraw {
            self.repaint_tabs();
        }
    }

    pub(super) unsafe fn drag_scroll(&mut self) {
        if let Some(drag) = self.drag
            && drag.scroll != 0
        {
            self.shift_tabs(drag.scroll);
            self.drag_to(drag.pointer.0, drag.pointer.1);
        } else {
            KillTimer(self.window, SCROLL_TIMER);
        }
    }

    pub(super) unsafe fn cancel_drag(&mut self) {
        let Some(drag) = self.drag.take() else { return };
        self.press = 0;
        if drag.scroll != 0 {
            KillTimer(self.window, SCROLL_TIMER);
        }
        if GetCapture() == self.window {
            ReleaseCapture();
        }
        if drag.moving {
            if drag.pane {
                self.repaint();
            } else {
                self.tab_start = drag.original_first;
                self.repaint_tabs();
            }
        }
    }

    pub(super) unsafe fn release_drag(&mut self, x: i32, y: i32, cmd: i32) {
        self.drag_to(x, y);
        let Some(drag) = self.drag else { return };
        let click = !drag.moving && cmd == self.press && cmd >= TAB_CMD;
        let first = self.tab_start;
        self.cancel_drag();
        if drag.pane {
            if let Some(target) = drag.target
                && self.can_swap()
            {
                let mut cfg = self.cfg.clone();
                if swap_slots(&mut cfg.tabs[self.index()], drag.source, target) {
                    self.save(cfg);
                }
            }
            return;
        }
        if click {
            PostMessageW(self.window, CMD, cmd as _, 0);
            return;
        }
        let Some(index) = drag
            .target
            .and_then(|t| destination(drag.source, t, self.cfg.tabs.len()))
        else {
            return;
        };
        // Keep active ID, pane IDs, running sessions and task dependencies intact.
        let mut cfg = self.cfg.clone();
        let tab = cfg.tabs.remove(drag.source);
        cfg.tabs.insert(index, tab);
        self.tab_start = first;
        self.save(cfg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_swaps_preserve_ids_dependencies_hidden_slots_and_options() {
        let mut tab = Tab::empty("group".into(), "Group".into(), 3);
        tab.panes[0].script = "main.py".into();
        tab.panes[0].auto_start = true;
        tab.panes[1].script = "worker.py".into();
        tab.panes[1].depends_on = tab.panes[0].id.clone();
        tab.panes[3].script = "hidden.py".into();
        let original = tab.panes.clone();
        assert!(swap_slots(&mut tab, 0, 1));
        assert_eq!(tab.panes[1], original[0]);
        assert_eq!(tab.panes[0].depends_on, tab.panes[1].id);
        assert!(swap_slots(&mut tab, 1, 2));
        assert_eq!(tab.panes[2], original[0]);
        assert_eq!(tab.panes[1], original[2]);
        assert_eq!(tab.panes[3], original[3]);
        let current = tab.panes.clone();
        for (start, end) in [(0, 0), (0, 3), (3, 1), (100, 0), (1, 99)] {
            assert!(!swap_slots(&mut tab, start, end));
        }
        assert_eq!(tab.panes, current);
    }

    #[test]
    fn only_title_hits_can_drag_panes() {
        for i in 0..4 {
            let base = 2000 + i * 100;
            assert_eq!(title_slot(base + TITLE), Some(i as usize));
            for button in [5, 6, 7, 8, 9, 10, 12, 13] {
                assert_eq!(title_slot(base + button), None);
            }
        }
        assert!(title_slot(TAB_CMD).is_none());
        let mut tab = Tab::empty("t".into(), "T".into(), 2);
        assert!(!swap_slots(&mut tab, 0, 1));
    }

    #[test]
    fn insertion_boundaries_do_not_offset_or_duplicate_the_source() {
        for count in 2..=40 {
            for source in 0..count {
                for boundary in 0..=count {
                    let mut order: Vec<_> = (0..count).collect();
                    if let Some(index) = destination(source, boundary, count) {
                        let moved = order.remove(source);
                        order.insert(index, moved);
                    } else {
                        assert!(boundary == source || boundary == source + 1);
                    }
                    let expected: Vec<_> = (0..boundary)
                        .filter(|&i| i != source)
                        .chain([source])
                        .chain((boundary..count).filter(|&i| i != source))
                        .collect();
                    assert_eq!(order, expected);
                }
            }
        }
        assert_eq!(destination(3, 1, 3), None);
        assert_eq!(destination(1, 4, 3), None);
    }
}
