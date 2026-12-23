//! Unit tests for the unified `src/synergy/bento/` engine.

use super::*;

fn slots(n: usize) -> Vec<String> {
    (1..=n).map(|i| format!("blk-{i:02}")).collect()
}

#[test]
fn v1_spec_and_freeform_smoke() {
    let raw = br#"{"schema_version":1,"mode":"freeform","preset":{"kind":"project","ratios":{"left":28,"center":42,"right":30},"row_weights":{"gantt":70,"execution":30},"collapsed":["browser"],"slot_bindings":{"project_conversation":"blk-01"}},"freeform":{"root":{"kind":"split","axis":"horizontal","ratio":0.5,"first":{"kind":"leaf","slot_id":"blk-01"},"second":{"kind":"leaf","slot_id":"blk-02"}},"magnified":null},"dashboard":{"filter":"attention","selected_agent":"a1","headless_suspend_vt":true}}"#;
    let spec = BentoLayoutSpec::from_json_bytes(raw).expect("valid");
    let rt = BentoLayoutSpec::from_json_bytes(&spec.to_json_bytes().unwrap()).unwrap();
    assert_eq!(spec, rt);
    for p in [
        &br#"{"schema_version":2,"mode":"preset"}"#[..],
        br#"{"schema_version":1,"mode":"preset","bogus":true}"#,
        br#"{"schema_version":1,"mode":"preset","preset":{"kind":"project","collapsed":["bad"]}}"#,
    ] {
        assert!(BentoLayoutSpec::from_json_bytes(p).is_err());
    }
    for tab in TabId::ALL {
        let mut m = LayoutModel::new(tab);
        m.set_collapsed(PaneId::Browser, true);
        let imp = LayoutModel::from_bento_spec(&m.to_bento_spec()).unwrap();
        assert_eq!(imp.tab, tab);
        assert!(imp.collapsed.contains(&PaneId::Browser));
    }
    let (mut l, b) = (FreeformLayout::new(), Rect::new(0.0, 0.0, 3440.0, 1440.0));
    l.tile_grid(&slots(12), 2, 6).unwrap();
    assert_eq!(l.compute_rects(b, 4.0).len(), 12);
    l.set_ephemeral("peek").unwrap();
    l.promote_ephemeral(Direction::Right).unwrap();
    l.toggle_magnify("peek").unwrap();
    assert!(l.dividers(b, 4.0).is_empty() && l.compute_rects(b, 4.0).len() == 1);
    l.toggle_magnify("peek").unwrap();
    l.close_slot("peek").unwrap();
    l.balance(None).unwrap();
    let t = l.dividers(b, 4.0)[0].node;
    let lines = l.snap_lines(t, b, 4.0);
    assert!((snap(lines[0] + 3.0, &lines, 6.0) - lines[0]).abs() < 1e-4);
    let r = l.ratio_at(t, lines[0], b, 4.0, (40.0, 20.0)).unwrap();
    l.set_ratio(t, r).unwrap();
    assert!(matches!(
        l.set_ratio(t, f32::NAN),
        Err(BentoError::InvalidRatio(_))
    ));
    let p = optimize_grid_dims(12, (3440.0, 1440.0), (7.8, 16.0), GridOptions::default());
    assert_eq!((p.rows, p.cols), (2, 6));
}

#[test]
fn herdr_prev_focus_insulated_from_tree_edits_and_consumed_once() {
    let mut l = FreeformLayout::new();
    let abc = ["a".into(), "b".into(), "c".into()];
    l.tile_grid(&abc, 1, 3).unwrap();
    l.set_focus("c").unwrap();
    l.set_focus("c").unwrap();
    assert_eq!((l.focused(), l.prev_focus()), (Some("c"), Some("a")));
    l.split_pane("b", "d", Direction::Down).unwrap();
    assert!(l.resize_focused(Direction::Left, 0.05));
    l.balance(None).unwrap();
    l.close_slot("d").unwrap();
    assert_eq!((l.focused(), l.prev_focus()), (Some("c"), Some("a")));
    l.add_split("e", Some("c"), Direction::Down).unwrap();
    assert_eq!((l.focused(), l.prev_focus()), (Some("e"), Some("a")));
    assert_eq!(l.close_focused().unwrap(), "e");
    assert_eq!((l.focused(), l.prev_focus()), (Some("a"), None));
    assert_eq!(l.close_focused().unwrap(), "a");
    assert_eq!((l.focused(), l.prev_focus()), (Some("b"), None));
}

#[test]
fn herdr_panes_after_split_matches_post_mutation_without_mutating() {
    let mut l = FreeformLayout::new();
    l.add_split("a", None, Direction::Right).unwrap();
    l.add_split("b", Some("a"), Direction::Right).unwrap();
    l.set_focus("a").unwrap();
    let (sig, before, b) = (
        l.topology_signature(),
        l.slots(),
        Rect::new(0.0, 0.0, 120.0, 40.0),
    );
    let pred = l
        .panes_after_split(Some("b"), "c", Direction::Down, b, 1.0)
        .unwrap();
    assert_eq!((l.topology_signature(), l.slots()), (sig, before));
    assert_eq!((l.focused(), l.prev_focus()), (Some("a"), Some("b")));
    let ins = PaneChromeInsets::default();
    let cr = pred.iter().find(|(id, _)| id == "c").unwrap().1;
    let sz = l
        .predict_split_terminal_size(Some("b"), "c", Direction::Down, b, 1.0, ins)
        .unwrap();
    assert_eq!(sz, inner_terminal_size(cr, ins));
    assert_eq!(
        inner_terminal_size(Rect::new(0.0, 0.0, 6.0, 6.0), ins),
        (4, 4)
    );
    assert_eq!(
        inner_terminal_size(Rect::new(0.0, 0.0, 10.0, 6.0), ins),
        (7, 4)
    );
    l.split_pane("b", "c", Direction::Down).unwrap();
    assert_eq!(pred, l.compute_rects(b, 1.0));
}

#[test]
fn herdr_overlap_first_find_in_direction_picks_largest_shared_border() {
    let mut l = FreeformLayout::new();
    l.add_split("lt", None, Direction::Right).unwrap();
    l.add_split("r", Some("lt"), Direction::Right).unwrap();
    l.split_pane("lt", "lb", Direction::Down).unwrap();
    l.set_ratio(l.parent_split("lt").unwrap(), 0.2).unwrap();
    let b = Rect::new(0.0, 0.0, 100.0, 40.0);
    let left = l.find_in_direction("r", Direction::Left, b, 1.0);
    assert_eq!(left.as_deref(), Some("lb"));
    assert_eq!(l.find_in_direction("r", Direction::Right, b, 1.0), None);
    l.set_focus("r").unwrap();
    let moved = l.focus_in_direction(Direction::Left, b, 1.0);
    assert_eq!(moved.as_deref(), Some("lb"));
    assert_eq!((l.focused(), l.prev_focus()), (Some("lb"), Some("r")));
}

#[test]
fn herdr_resize_focused_outer_edge_fallback_and_nan_sanitization() {
    let (b, mut l) = (Rect::new(0.0, 0.0, 100.0, 40.0), FreeformLayout::new());
    let abc = ["a".into(), "b".into(), "c".into()];
    l.tile_grid(&abc, 1, 3).unwrap();
    let w = |l: &FreeformLayout, i: usize| l.compute_rects(b, 0.0)[i].1.w;
    l.set_focus("a").unwrap();
    let a0 = w(&l, 0);
    assert!(l.resize_focused(Direction::Left, 0.1) && w(&l, 0) < a0);
    l.set_focus("b").unwrap();
    let b0 = w(&l, 1);
    assert!(l.resize_focused(Direction::Right, 0.1) && w(&l, 1) > b0);
    l.set_focus("c").unwrap();
    let c0 = w(&l, 2);
    assert!(l.resize_focused(Direction::Right, 0.1) && w(&l, 2) < c0);
    assert!(!l.resize_focused(Direction::Up, 0.1));
    let split = l.parent_split("c").unwrap();
    for bad in [f32::NAN, f32::INFINITY] {
        l.set_raw_ratio_for_test(split, bad);
        assert!(l.resize_focused(Direction::Left, 0.1));
        l.validate().unwrap();
    }
    assert!(!l.resize_focused(Direction::Left, f32::NAN));
}

#[test]
fn herdr_topology_signature_tracks_structure_not_ratios() {
    let mut l = FreeformLayout::new();
    l.add_split("a", None, Direction::Right).unwrap();
    let s1 = l.topology_signature();
    l.add_split("b", Some("a"), Direction::Right).unwrap();
    let s2 = l.topology_signature();
    assert_ne!(s1, s2);
    l.set_ratio(l.parent_split("a").unwrap(), 0.35).unwrap();
    assert!(l.resize_focused(Direction::Right, 0.05));
    l.set_focus("a").unwrap();
    assert_eq!(l.topology_signature(), s2);
    l.toggle_magnify("a").unwrap();
    assert_ne!(l.topology_signature(), s2);
    l.toggle_magnify("a").unwrap();
    l.swap("a", "b").unwrap();
    assert_ne!(l.topology_signature(), s2);
}

#[test]
fn preset_switch_normalizes_collapsed_and_filters_live_capabilities() {
    let mut spec = BentoLayoutSpec::preset_default(PresetKind::Learn);
    let col = vec!["learn_queue".into(), "browser".into(), "browser".into()];
    spec.preset.as_mut().unwrap().collapsed = col;
    let blks = slots(9);
    let map = transition_bento_spec(
        &mut spec,
        PageViewMode::Preset,
        Some(PresetKind::Project),
        Some(&blks),
        None,
    );
    spec.validate().unwrap();
    assert_eq!(spec.preset.as_ref().unwrap().collapsed, vec!["browser"]);
    assert_eq!(map.bound.len(), 7);
    assert_eq!(map.overflow, vec!["blk-08", "blk-09"]);
    for from in PresetKind::ALL {
        for to in PresetKind::ALL {
            let mut s = BentoLayoutSpec::preset_default(from);
            let all = preset_slots(from).iter().map(|n| (*n).to_owned()).collect();
            s.preset.as_mut().unwrap().collapsed = all;
            transition_bento_spec(&mut s, PageViewMode::Preset, Some(to), None, None);
            s.validate().expect("all 5x5 transitions must validate");
        }
    }
    let caps = PaneCapabilities {
        browser: false,
        terminal: true,
    };
    let keep = [
        PaneId::ProjectConversation,
        PaneId::Execution,
        PaneId::Terminal,
    ];
    let filter = LivePaneFilter::only(caps, keep);
    let live_slots = LayoutPreset::project().live_slot_names(&filter);
    assert_eq!(
        live_slots,
        vec!["project_conversation", "execution", "terminal"]
    );
    let wire = BentoLayoutSpec::preset_default(PresetKind::Project);
    let model = LayoutModel::from_bento_spec(&wire).unwrap();
    let snap = model.compute_viewport_with_filter(Viewport::new(160, 40), &filter);
    assert_eq!(
        snap.pane(PaneId::Arch).unwrap().visibility,
        Visibility::Unavailable
    );
    assert_eq!(
        snap.pane(PaneId::Terminal).unwrap().visibility,
        Visibility::Visible
    );
    assert!(snap.visible_rects_non_overlapping());
    let mut ff = FreeformLayout::new();
    ff.tile_grid(&slots(5), 1, 5).unwrap();
    let saved_ff = Some(ff.to_spec());
    let mut live = BentoLayoutSpec::freeform_default(ff.to_spec());
    let m = transition_bento_spec(
        &mut live,
        PageViewMode::Preset,
        Some(PresetKind::Project),
        None,
        Some(&live_slots),
    );
    assert_eq!(m.bound.len(), 3);
    assert_eq!(m.overflow, vec!["blk-04", "blk-05"]);
    transition_bento_spec(&mut live, PageViewMode::Dashboard, None, None, None);
    assert!(live.dashboard.as_ref().unwrap().headless_suspend_vt);
    transition_bento_spec(&mut live, PageViewMode::Freeform, None, None, None);
    assert_eq!(live.freeform, saved_ff);
}
