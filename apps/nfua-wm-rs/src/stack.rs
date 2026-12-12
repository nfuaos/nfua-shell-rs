//! Stacking order as a pure function: layers, raise order and transients.

use std::collections::{HashMap, HashSet};
use x11rb::protocol::xproto::Window;

/// Stacking layers, bottom to top.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Layer {
    Desktop,
    Below,
    Normal,
    Above,
    Dock,
    Fullscreen,
    Popup,
    /// Trusted authentication and security surfaces (the polkit password prompt): over
    /// everything the WM stacks, a fullscreen window included, so a prompt is never hidden.
    Secure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item {
    pub win: Window,
    pub layer: Layer,
    pub parent: Option<Window>,
}

/// Layer of a managed popup (notification, tooltip, splash): above everything, except that a
/// foreign one (not of the game, not of the window in use) never covers a fullscreen game; it
/// gives way to `Above`, below `Fullscreen`, so the game keeps direct scan-out.
pub fn popup_layer(layer: Layer, yields_to_fullscreen: bool) -> Layer {
    if layer == Layer::Popup && yields_to_fullscreen {
        Layer::Above
    } else {
        layer
    }
}

/// Final bottom-to-top order for `items` (given in raise order, oldest first).
///
/// A transient sits directly above its parent and is lifted into the parent's layer; one that
/// belongs to a higher layer by itself stays there. Parent cycles are broken instead of looping.
pub fn order(items: &[Item]) -> Vec<Window> {
    let by_win: HashMap<Window, &Item> = items.iter().map(|i| (i.win, i)).collect();
    let mut roots: Vec<&Item> = Vec::new();
    let mut children: HashMap<Window, Vec<Window>> = HashMap::new();
    for it in items {
        match it.parent.filter(|p| *p != it.win).and_then(|p| by_win.get(&p)) {
            Some(p) if effective_layer(&by_win, p) >= it.layer && !in_cycle(&by_win, it.win) => {
                children.entry(p.win).or_default().push(it.win);
            }
            _ => roots.push(it),
        }
    }
    roots.sort_by_key(|i| i.layer);
    let mut out = Vec::with_capacity(items.len());
    for r in roots {
        // Depth-first; children pushed reversed so that the oldest is emitted first (lowest).
        let mut todo = vec![r.win];
        while let Some(w) = todo.pop() {
            out.push(w);
            todo.extend(children.get(&w).into_iter().flatten().rev());
        }
    }
    out
}

fn ancestors(by_win: &HashMap<Window, &Item>, win: Window) -> (Vec<Window>, bool) {
    let mut seen = HashSet::from([win]);
    let mut chain = Vec::new();
    let mut cur = win;
    while let Some(p) = by_win.get(&cur).and_then(|i| i.parent).filter(|p| by_win.contains_key(p)) {
        if !seen.insert(p) {
            return (chain, p == win);
        }
        chain.push(p);
        cur = p;
    }
    (chain, false)
}

fn in_cycle(by_win: &HashMap<Window, &Item>, win: Window) -> bool {
    ancestors(by_win, win).1
}

fn effective_layer(by_win: &HashMap<Window, &Item>, it: &Item) -> Layer {
    ancestors(by_win, it.win).0.iter().map(|w| by_win[w].layer).fold(it.layer, Layer::max)
}

/// Minimal restack: the slice of `new` (both bottom to top) that has to be re-placed.
pub fn changed_span(old: &[Window], new: &[Window]) -> std::ops::Range<usize> {
    let top = old.iter().rev().zip(new.iter().rev()).take_while(|(a, b)| a == b).count();
    if top == new.len() {
        return 0..0;
    }
    let room = old.len().min(new.len()) - top.min(old.len());
    let bottom = old.iter().zip(new).take(room).take_while(|(a, b)| a == b).count();
    bottom..new.len() - top
}

#[cfg(test)]
mod tests {
    use super::*;

    fn it(win: Window, layer: Layer, parent: Option<Window>) -> Item {
        Item { win, layer, parent }
    }

    #[test]
    fn layers_beat_raise_order() {
        let o = order(&[
            it(1, Layer::Dock, None),
            it(2, Layer::Fullscreen, None),
            it(3, Layer::Normal, None),
            it(4, Layer::Desktop, None),
            it(5, Layer::Above, None),
            it(6, Layer::Normal, None),
            it(7, Layer::Below, None),
        ]);
        assert_eq!(o, [4, 7, 3, 6, 5, 1, 2]);
    }

    #[test]
    fn secure_surfaces_cover_fullscreen_docks_and_popups_whatever_the_raise_order() {
        // The fullscreen window and the dock were raised after the prompt (focus and restack
        // events after it mapped): the prompt stays on top all the same.
        let o = order(&[
            it(9, Layer::Secure, None),
            it(1, Layer::Normal, None),
            it(2, Layer::Fullscreen, None),
            it(3, Layer::Dock, None),
            it(4, Layer::Popup, None),
            it(5, Layer::Above, None),
        ]);
        assert_eq!(o, [1, 5, 3, 2, 4, 9]);
        assert_eq!(o.last(), Some(&9));
        // A dialog of the fullscreen window never climbs over the prompt either.
        let o = order(&[it(9, Layer::Secure, None), it(2, Layer::Fullscreen, None), it(7, Layer::Normal, Some(2))]);
        assert_eq!(o, [2, 7, 9]);
        // Nor does one the prompt itself would be transient for.
        let o = order(&[it(2, Layer::Fullscreen, None), it(9, Layer::Secure, Some(2))]);
        assert_eq!(o, [2, 9]);
        assert!(Layer::Secure > Layer::Popup && Layer::Popup > Layer::Fullscreen && Layer::Fullscreen > Layer::Dock);
    }

    #[test]
    fn restacking_the_fullscreen_window_moves_nothing_over_the_prompt() {
        let before = order(&[it(2, Layer::Fullscreen, None), it(3, Layer::Dock, None), it(9, Layer::Secure, None)]);
        // The fullscreen window is raised again (focus came back to it, a click, a restack).
        let after = order(&[it(3, Layer::Dock, None), it(9, Layer::Secure, None), it(2, Layer::Fullscreen, None)]);
        assert_eq!(before, after);
        assert!(changed_span(&before, &after).is_empty(), "no restack at all");
    }

    #[test]
    fn dialogs_stay_directly_above_their_parent() {
        // Dialog 10 belongs to 1, which was raised after 10; 11 is a nested dialog.
        let o = order(&[
            it(10, Layer::Normal, Some(1)),
            it(11, Layer::Normal, Some(10)),
            it(1, Layer::Normal, None),
            it(2, Layer::Normal, None),
            it(12, Layer::Normal, Some(1)),
        ]);
        assert_eq!(o, [1, 10, 11, 12, 2]);
    }

    #[test]
    fn dialog_is_lifted_into_a_higher_parent_layer_but_never_pulled_down() {
        let o = order(&[
            it(9, Layer::Normal, Some(1)),
            it(1, Layer::Fullscreen, None),
            it(2, Layer::Dock, None),
            it(8, Layer::Above, Some(3)),
            it(3, Layer::Normal, None),
            it(4, Layer::Normal, None),
        ]);
        assert_eq!(o, [3, 4, 8, 2, 1, 9]);
    }

    #[test]
    fn transient_cycles_and_unknown_parents_lose_nothing() {
        let o = order(&[
            it(1, Layer::Normal, Some(2)),
            it(2, Layer::Normal, Some(1)),
            it(3, Layer::Normal, Some(1)),
            it(4, Layer::Normal, Some(4)),
            it(5, Layer::Normal, Some(999)),
        ]);
        let mut sorted = o.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, [1, 2, 3, 4, 5]);
    }

    /// Replays the span the way the WM does and checks the result matches for all small cases.
    #[test]
    fn changed_span_reproduces_the_new_order() {
        fn replay(old: &[u32], new: &[u32]) -> Vec<u32> {
            let mut real: Vec<u32> = old.to_vec();
            // New windows appear on top of the real stack, like freshly created frames.
            real.extend(new.iter().filter(|w| !old.contains(w)));
            real.retain(|w| new.contains(w));
            for i in changed_span(old, new).rev() {
                let w = new[i];
                real.retain(|&x| x != w);
                let at = match new.get(i + 1) {
                    Some(above) => real.iter().position(|x| x == above).unwrap(),
                    None => real.len(),
                };
                real.insert(at, w);
            }
            real
        }
        let lists: &[&[u32]] = &[
            &[], &[1], &[1, 2], &[2, 1], &[1, 2, 3, 4], &[2, 3, 4, 1], &[4, 1, 2, 3], &[3, 4, 1, 2],
            &[1, 3, 2, 4], &[1, 2, 4], &[2, 4], &[1, 2, 3, 4, 5], &[5, 1, 2, 3, 4], &[1, 2, 5, 3, 4],
        ];
        for old in lists {
            for new in lists {
                // Removed windows leave the applied list before the next restack.
                let old: Vec<u32> = old.iter().copied().filter(|w| new.contains(w)).collect();
                assert_eq!(replay(&old, new), *new, "{old:?} -> {new:?}");
            }
        }
        assert!(changed_span(&[1, 2, 3], &[1, 2, 3]).is_empty());
        assert_eq!(changed_span(&[1, 2, 3], &[1, 3, 2]), 1..3);
    }
}
