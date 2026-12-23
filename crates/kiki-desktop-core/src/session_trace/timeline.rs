//! Finishing touches on a parsed timeline.

use super::{MediaClickPoint, TraceBlock, describe::summarize_tool_call_zh};

fn media_source_rank(source: &str) -> u8 {
    match source {
        "pre_action_baseline" | "initial_screen" => 0,
        "post_action" | "desktop_observe" | "roi_zoom" => 1,
        _ => 2,
    }
}

fn is_pre_action_media_source(source: &str) -> bool {
    matches!(source, "pre_action_baseline" | "initial_screen")
}

/// DeepSeek timeline #3: order pre-action frames before post-action frames for
/// every tool call and attach the normalized `clickPoint` overlay on matching
/// pre-action frames.
pub(super) fn finalize_tool_call_media_and_summaries(timeline: &mut [TraceBlock]) {
    for block in timeline.iter_mut() {
        let TraceBlock::ToolCall {
            images,
            click_points,
            summary_zh,
            tool_name,
            arguments,
            ..
        } = block
        else {
            continue;
        };
        if summary_zh.is_none() {
            *summary_zh = Some(summarize_tool_call_zh(tool_name, arguments));
        }
        images.sort_by_key(|media| (media_source_rank(&media.source), media.seq));
        if click_points.is_empty() {
            continue;
        }
        for media in images.iter_mut() {
            if !is_pre_action_media_source(&media.source) {
                continue;
            }
            let matched = click_points
                .iter()
                .find(|pt| {
                    media.observation_id.is_some()
                        && pt.observation_id.is_some()
                        && pt.observation_id == media.observation_id
                })
                .or_else(|| click_points.first());
            if let Some(point) = matched {
                media.click_point = Some(MediaClickPoint {
                    x: point.x,
                    y: point.y,
                    normalized: Some(true),
                });
            }
        }
    }
}

/// Places the initial context injection (`injection_index == 0`) at index 0,
/// ahead of the first user turn even when `context_injected` was journaled
/// with a higher `seq`; all remaining blocks keep ascending `seq` order with
/// stable tie-breaking on original push order.
pub(super) fn sort_timeline_with_initial_context_first(timeline: &mut [TraceBlock]) {
    timeline.sort_by_key(|block| {
        let rank = if block.is_initial_context() { 0u8 } else { 1u8 };
        (rank, block.seq())
    });
}
