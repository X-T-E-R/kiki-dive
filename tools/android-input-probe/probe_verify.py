#!/usr/bin/env python3
"""Independent verifier for the Android input probe JSONL (M2 / M3 / M6).

Input is only what the probe Activity on the receiving phone wrote to
getExternalFilesDir(null)/probe_events.jsonl (pulled over ADB). Nothing here reads a sender
request body: every coordinate, pressure, contact extent and text value is what the receiving
Android Activity observed.

Standard library only.

Public API
----------
parse_jsonl(lines) -> list[dict]
verify_nine_point_accuracy(events, targets, tolerance_px, *, device_id=None) -> dict
verify_pressure_monotonicity(events, expected_levels, *, device_id=None) -> dict
verify_contact_extent_monotonicity(events, *, device_id=None) -> dict
verify_read_vs_fling(read_samples, fling_samples, *, read_scroll_deltas=None, fling_scroll_deltas=None) -> dict
verify_text_delivery(events, expected_text, *, expected_paste_count=1, expected_enter_count=None, expected_submit_count=None) -> dict
touch_events(events, device_id=None) -> list[dict]

Every verify_* returns a dict with at least {"passed": bool, "reason": str} plus the numeric
details used to decide it. Run `python tools/android-input-probe/probe_verify.py --self-test`
for built-in positive and negative cases.
"""

from __future__ import annotations

import argparse
import json
import math
import re
import statistics
import sys
from typing import Any, Iterable, Iterator, Sequence

TOUCH_KIND = "touch"

# ACTION_DOWN, ACTION_MOVE, ACTION_POINTER_DOWN: pointer samples that describe an active
# contact. ACTION_UP / ACTION_POINTER_UP / ACTION_CANCEL are excluded so the trailing zero
# pressure or lifted pointer does not blur pressure / extent medians.
_ACTIVE_ACTIONS = frozenset((0, 2, 5))

_SIZE_TAG_RE = re.compile(r"^([wh])(\d+)$", re.IGNORECASE)

_EPS = 1e-6


# ---------------------------------------------------------------------------------------------
# Parsing / filtering helpers
# ---------------------------------------------------------------------------------------------


def parse_jsonl(lines: Any) -> list[dict]:
    """Parse probe JSONL into a list of event dicts.

    `lines` may be a single str/bytes blob, a path-like iterable of str/bytes lines, or any
    iterable of lines (a trailing newline on each line is fine). Blank lines are skipped.
    Malformed JSON or a non-object record raises ValueError naming the 1-based line number and
    a bounded preview; nothing is silently dropped.
    """
    events: list[dict] = []
    for lineno, raw in _iter_nonempty_lines(lines):
        try:
            obj = json.loads(raw)
        except json.JSONDecodeError as exc:
            preview = raw if len(raw) <= 160 else raw[:157] + "..."
            raise ValueError(f"invalid JSON on line {lineno}: {exc}; raw={preview!r}") from exc
        if not isinstance(obj, dict):
            raise ValueError(f"line {lineno}: expected a JSON object, got {type(obj).__name__}")
        events.append(obj)
    return events


def _iter_nonempty_lines(lines: Any) -> Iterator[tuple[int, str]]:
    if isinstance(lines, (bytes, bytearray)):
        text = lines.decode("utf-8")
        raw_lines = text.splitlines()
    elif isinstance(lines, str):
        raw_lines = lines.splitlines()
    else:
        raw_lines = []
        for item in lines:
            if isinstance(item, (bytes, bytearray)):
                item = item.decode("utf-8")
            elif not isinstance(item, str):
                raise ValueError(f"line item is neither str nor bytes: {type(item).__name__}")
            raw_lines.extend(item.splitlines() if ("\n" in item or "\r" in item) else [item])
    result = []
    for index, raw in enumerate(raw_lines):
        stripped = raw.strip()
        if stripped:
            result.append((index + 1, stripped))
    return iter(result)


def _is_touch_event(ev: dict) -> bool:
    if ev.get("kind") == TOUCH_KIND:
        return isinstance(ev.get("pointers"), list)
    return "actionMasked" in ev and isinstance(ev.get("pointers"), list)


def touch_events(events: Iterable[dict], device_id: int | None = None) -> list[dict]:
    """Return touch events from `events`, optionally restricted to one input deviceId."""
    result = []
    for ev in events:
        if not isinstance(ev, dict) or not _is_touch_event(ev):
            continue
        if device_id is not None and ev.get("deviceId") != device_id:
            continue
        result.append(ev)
    return result


def _iter_pointer_samples(ev: dict) -> Iterator[dict]:
    """Yield pointer dicts from the current sample and history of an active touch event."""
    action = ev.get("actionMasked")
    if action not in _ACTIVE_ACTIONS:
        return
    for pointer in ev.get("pointers", []) or []:
        if isinstance(pointer, dict):
            yield pointer
    for entry in ev.get("history", []) or []:
        if not isinstance(entry, dict):
            continue
        for pointer in entry.get("pointers", []) or []:
            if isinstance(pointer, dict):
                yield pointer


def _is_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(float(value))


def _median_or_none(values: Sequence[float]) -> float | None:
    return statistics.median(values) if values else None


def _level_key(value: Any) -> str:
    if isinstance(value, bool):
        return str(value)
    if isinstance(value, (int, float)) and math.isfinite(float(value)):
        number = float(value)
        return str(int(number)) if number.is_integer() else str(number)
    if isinstance(value, str):
        stripped = value.strip()
        try:
            number = float(stripped)
        except ValueError:
            return stripped
        return str(int(number)) if number.is_integer() else str(number)
    return str(value)


# ---------------------------------------------------------------------------------------------
# M2: nine-point coordinate accuracy
# ---------------------------------------------------------------------------------------------


def verify_nine_point_accuracy(
    events: Iterable[dict],
    targets: Sequence[Any],
    tolerance_px: float,
    *,
    device_id: int | None = None,
) -> dict:
    """Check the nine-point grid taps against receiver-observed coordinates.

    `targets` are expected receiver coordinates in the order the taps were sent (each item is
    {"x": .., "y": ..} or an (x, y) pair). Each target must correspond to exactly one
    ACTION_DOWN touch event; the actual point is pointer 0's `x`/`y` logged by the probe.
    Per point: e_inf = max(|actual_x - target_x|, |actual_y - target_y|), passing when
    e_inf <= tolerance_px. Extra or missing DOWN events fail ("each of the nine points must
    fire exactly once").
    """
    if not _is_number(tolerance_px) or float(tolerance_px) < 0.0:
        raise ValueError(f"tolerance_px must be a finite number >= 0, got {tolerance_px!r}")
    tolerance = float(tolerance_px)

    normalized_targets: list[tuple[float, float]] = []
    for index, target in enumerate(targets):
        if isinstance(target, dict):
            tx, ty = target.get("x"), target.get("y")
        elif isinstance(target, (tuple, list)) and len(target) >= 2:
            tx, ty = target[0], target[1]
        else:
            raise ValueError(f"target[{index}] must be {{'x','y'}} or (x, y), got {target!r}")
        if not (_is_number(tx) and _is_number(ty)):
            raise ValueError(f"target[{index}] has non-finite coordinates: x={tx!r}, y={ty!r}")
        normalized_targets.append((float(tx), float(ty)))

    downs = [ev for ev in touch_events(events, device_id) if ev.get("actionMasked") == 0]

    points: list[dict] = []
    errors: list[float] = []
    for index, (tx, ty) in enumerate(normalized_targets):
        entry: dict = {
            "index": index,
            "target": {"x": tx, "y": ty},
            "actual": None,
            "e_inf_px": None,
            "passed": False,
        }
        if index < len(downs):
            pointers = downs[index].get("pointers") or []
            primary = pointers[0] if pointers else None
            if isinstance(primary, dict) and _is_number(primary.get("x")) and _is_number(primary.get("y")):
                ax = float(primary["x"])
                ay = float(primary["y"])
                e_inf = max(abs(ax - tx), abs(ay - ty))
                errors.append(e_inf)
                entry["actual"] = {"x": ax, "y": ay}
                entry["e_inf_px"] = e_inf
                entry["passed"] = e_inf <= tolerance + 1e-9
        points.append(entry)

    max_e_inf = max(errors) if errors else None
    failing = [p for p in points if not p["passed"]]

    if not normalized_targets:
        passed = False
        reason = "no targets supplied"
    elif len(downs) != len(normalized_targets):
        passed = False
        reason = (
            f"expected {len(normalized_targets)} ACTION_DOWN touches (one per target), "
            f"observed {len(downs)}"
        )
    elif failing:
        passed = False
        first = failing[0]
        reason = (
            f"{len(failing)} target(s) exceed tolerance {tolerance:g} px; "
            f"max e_inf={max_e_inf:.3f} px, first failing index {first['index']} "
            f"e_inf={first['e_inf_px']:.3f} px"
        )
    else:
        passed = True
        reason = f"ok: all {len(points)} targets within {tolerance:g} px (max e_inf={max_e_inf:.3f} px)"

    return {
        "passed": passed,
        "reason": reason,
        "tolerance_px": tolerance,
        "target_count": len(normalized_targets),
        "down_count": len(downs),
        "max_e_inf_px": max_e_inf,
        "points": points,
    }


# ---------------------------------------------------------------------------------------------
# M6: pressure and contact extent monotonicity
# ---------------------------------------------------------------------------------------------


def verify_pressure_monotonicity(
    events: Iterable[dict],
    expected_levels: Sequence[Any],
    *,
    device_id: int | None = None,
) -> dict:
    """Check that receiver pressure medians strictly increase across the expected raw levels.

    Primary grouping uses the probe's `pressure_level` tag (the raw evdev level selected on
    the Input page for that touch, e.g. [128, 256, 512, 768, 1023]); this is the strict
    raw-level -> app-pressure check. If no touch event carries a matching tag, the verifier
    falls back to grouping untagged events by their observed median pressure nearest to the
    expected normalized level (level/1024 when levels exceed 1.0, otherwise the level itself).
    The fallback still fails on missing levels and constant pressure, but cannot prove the
    raw-to-app direction: prefer selecting the pressure tag for every level.

    Samples are `pressure` values from active pointer samples (current + history; UP samples
    excluded). A level with no samples is reported as missing with median None: it is never
    filled with zero. Medians must satisfy median[0] < median[1] < ... strictly.
    """
    expected = list(expected_levels)
    if not expected:
        raise ValueError("expected_levels must not be empty")
    keys = [_level_key(level) for level in expected]
    if len(set(keys)) != len(keys):
        raise ValueError(f"expected_levels contains duplicate levels: {expected!r}")

    active = touch_events(events, device_id)
    tagged = False
    for ev in active:
        level = ev.get("pressure_level")
        if level is not None and _level_key(level) in keys:
            tagged = True
            break

    samples: dict[str, list[float]] = {key: [] for key in keys}
    if tagged:
        grouping = "pressure_level_tag"
        for ev in active:
            level = ev.get("pressure_level")
            if level is None:
                continue
            key = _level_key(level)
            if key not in samples:
                continue
            for pointer in _iter_pointer_samples(ev):
                pressure = pointer.get("pressure")
                if _is_number(pressure):
                    samples[key].append(float(pressure))
    else:
        grouping = "observed_nearest_expected"
        divisor = 1024.0 if max(float(level) for level in expected) > 1.0 else 1.0
        centers = [float(level) / divisor for level in expected]
        for ev in active:
            values = [
                float(pointer["pressure"])
                for pointer in _iter_pointer_samples(ev)
                if _is_number(pointer.get("pressure"))
            ]
            if not values:
                continue
            representative = statistics.median(values)
            nearest = min(range(len(centers)), key=lambda i: abs(representative - centers[i]))
            samples[keys[nearest]].extend(values)

    per_level: list[dict] = []
    medians: list[float | None] = []
    missing: list[Any] = []
    for level, key in zip(expected, keys):
        values = samples[key]
        if values:
            median = statistics.median(values)
            per_level.append({
                "level": level,
                "samples": len(values),
                "median": median,
                "min": min(values),
                "max": max(values),
            })
            medians.append(median)
        else:
            per_level.append({
                "level": level,
                "samples": 0,
                "median": None,
                "min": None,
                "max": None,
            })
            medians.append(None)
            missing.append(level)

    if missing:
        passed = False
        reason = (
            f"missing samples for level(s) {missing}; not zero-filled "
            f"(expected levels {expected})"
        )
    else:
        decreasing_pair = None
        for i in range(len(medians) - 1):
            left, right = medians[i], medians[i + 1]
            assert left is not None and right is not None
            if not (left < right):
                decreasing_pair = (expected[i], left, expected[i + 1], right)
                break
        if decreasing_pair is not None:
            passed = False
            lvl_a, med_a, lvl_b, med_b = decreasing_pair
            reason = (
                f"median pressure is not strictly increasing: level {lvl_a} median "
                f"{med_a:.6g} vs level {lvl_b} median {med_b:.6g}"
            )
        else:
            passed = True
            reason = (
                f"ok ({grouping}): medians strictly increase across {len(expected)} levels "
                f"({', '.join(f'{m:.6g}' for m in medians)})"
            )

    return {
        "passed": passed,
        "reason": reason,
        "grouping": grouping,
        "expected_levels": expected,
        "per_level": per_level,
        "medians": medians,
        "missing_levels": missing,
    }


def _sweep_channel_medians(entries: list[tuple[int, str, dict]], channel: str) -> list[float | None]:
    return [_median_or_none(entry[2][channel]) for entry in entries]


def _is_non_decreasing(values: Sequence[float | None]) -> bool:
    if any(v is None for v in values):
        return False
    for i in range(len(values) - 1):
        left = values[i]
        right = values[i + 1]
        assert left is not None and right is not None
        if right < left - _EPS:
            return False
    return True


def _varies(values: Sequence[float | None]) -> bool:
    if not values or values[0] is None or values[-1] is None:
        return False
    if not _is_non_decreasing(values):
        return False
    return values[-1] > values[0] + _EPS


def _evaluate_sweep(label: str, buckets: dict[int, dict]) -> dict:
    entries = [(value, bucket["tag"], bucket) for value, bucket in sorted(buckets.items())]
    tags = [entry[1] for entry in entries]
    samples = {entry[1]: entry[2]["sample_count"] for entry in entries}
    major = _sweep_channel_medians(entries, "major")
    minor = _sweep_channel_medians(entries, "minor")
    size = _sweep_channel_medians(entries, "size")

    if len(entries) < 2:
        return {
            "tags": tags,
            "samples": samples,
            "major_medians": major,
            "minor_medians": minor,
            "size_medians": size,
            "major_monotonic": False,
            "minor_monotonic": False,
            "major_varies": False,
            "minor_varies": False,
            "size_monotonic": False,
            "size_varies": False,
            "ok": False,
            "reason": f"{label} sweep needs at least 2 distinct size tags, observed {tags}",
        }

    major_monotonic = _is_non_decreasing(major)
    minor_monotonic = _is_non_decreasing(minor)
    major_varies = _varies(major)
    minor_varies = _varies(minor)
    size_monotonic = _is_non_decreasing(size)
    size_varies = _varies(size)

    if not major_monotonic and not minor_monotonic:
        reason = f"{label} sweep: touchMajor and touchMinor are not monotonically non-decreasing across {tags}"
    elif not major_monotonic:
        reason = f"{label} sweep: touchMajor is not monotonically non-decreasing across {tags}"
    elif not minor_monotonic:
        reason = f"{label} sweep: touchMinor is not monotonically non-decreasing across {tags}"
    elif not (major_varies or minor_varies):
        reason = (
            f"{label} sweep: neither touchMajor nor touchMinor varies across {tags} "
            f"(constant values are not a real extent signal)"
        )
    else:
        reason = f"ok: {label} sweep monotonic non-decreasing across {tags}"

    return {
        "tags": tags,
        "samples": samples,
        "major_medians": major,
        "minor_medians": minor,
        "size_medians": size,
        "major_monotonic": major_monotonic,
        "minor_monotonic": minor_monotonic,
        "major_varies": major_varies,
        "minor_varies": minor_varies,
        "size_monotonic": size_monotonic,
        "size_varies": size_varies,
        "ok": major_monotonic and minor_monotonic and (major_varies or minor_varies),
        "reason": reason,
    }


def verify_contact_extent_monotonicity(
    events: Iterable[dict],
    *,
    device_id: int | None = None,
) -> dict:
    """Check touchMajor / touchMinor monotonicity against tagged contact width/height sweeps.

    Size tags come from the probe's `size_tag` field:
      - width sweep ("W128", "W256", "W512", "W768"): contact width grows, height fixed at 384
      - height sweep ("H128", "H256", "H512", "H768"): swapped orientation (width fixed 384,
        contact height grows)
    For each family, tags are ordered by their numeric value. Modifiers allowed by M6:
      - driver axis swap: either channel may carry the growing axis, so touchMajor and
        touchMinor are checked independently for non-decreasing medians
      - driver max/min normalisation, halving, IDC scaling: only monotonic order matters
    A channel is "visible" when its medians are non-decreasing and actually change
    (first < last). A sweep passes when both channels are non-decreasing and at least one of
    them really varies; both sweeps (width and height) must pass. Constant touchMajor=1.0 /
    touchMinor=1.0 fails. A driver that only reports a varying touchMajor passes with
    capabilities.touch_minor == False so the caller can report only major as verified.

    If no touch event carries a size tag, the verifier falls back to splitting untagged
    gestures chronologically into the standard 8-condition order
    W128, W256, W512, W768, H128, H256, H512, H768, requiring equal chunks. Tagged logs are
    always preferred because they prove which sweep each gesture belonged to.
    """
    buckets: dict[str, dict[int, dict]] = {"w": {}, "h": {}}
    unparsed_tags: set[str] = set()
    touch_list = touch_events(events, device_id)
    fallback_note = ""

    def new_bucket(tag: str) -> dict:
        return {"tag": tag, "major": [], "minor": [], "size": [], "sample_count": 0}

    def add_samples(bucket: dict, pointers: Sequence[dict]) -> None:
        for pointer in pointers:
            bucket["sample_count"] += 1
            for channel, key in (("major", "touchMajor"), ("minor", "touchMinor"), ("size", "size")):
                raw = pointer.get(key)
                if _is_number(raw):
                    bucket[channel].append(float(raw))

    tagged_events = [
        ev for ev in touch_list
        if isinstance(ev.get("size_tag"), str) and _SIZE_TAG_RE.match(ev.get("size_tag").strip())
    ]
    if tagged_events:
        grouping = "size_tag"
        for ev in touch_list:
            tag = ev.get("size_tag")
            if not isinstance(tag, str):
                continue
            stripped = tag.strip()
            match = _SIZE_TAG_RE.match(stripped)
            if not match:
                unparsed_tags.add(tag)
                continue
            family = match.group(1).lower()
            value = int(match.group(2))
            samples = list(_iter_pointer_samples(ev))
            if not samples:
                continue
            bucket = buckets[family].get(value)
            if bucket is None or bucket["tag"] != stripped:
                bucket = new_bucket(stripped)
                buckets[family][value] = bucket
            add_samples(bucket, samples)
    else:
        # Fallback for logs produced without touching the size-tag button: split active
        # gestures chronologically into the standard 8-condition order
        # W128, W256, W512, W768, H128, H256, H512, H768 and require equal chunk sizes.
        grouping = "chronological_gesture_order"
        gestures: list[list[dict]] = []
        current: list[dict] | None = None
        for ev in touch_list:
            action = ev.get("actionMasked")
            if action == 0:
                if current:
                    gestures.append(current)
                current = []
            if current is None:
                continue
            samples = list(_iter_pointer_samples(ev))
            if samples:
                current.extend(samples)
            if action in (1, 3):
                if current:
                    gestures.append(current)
                current = None
        if current:
            gestures.append(current)
        standard_sweep = (
            ("W128", 128), ("W256", 256), ("W512", 512), ("W768", 768),
            ("H128", 128), ("H256", 256), ("H512", 512), ("H768", 768),
        )
        if len(gestures) >= len(standard_sweep) and len(gestures) % len(standard_sweep) == 0:
            chunk = len(gestures) // len(standard_sweep)
            for index, (tag, value) in enumerate(standard_sweep):
                family = tag[0].lower()
                bucket = new_bucket(tag)
                for gesture_samples in gestures[index * chunk:(index + 1) * chunk]:
                    add_samples(bucket, gesture_samples)
                buckets[family][value] = bucket
        else:
            fallback_note = (
                "no size_tag on touch events and untagged fallback needs a multiple of 8 "
                "gestures in standard order W128,W256,W512,W768,H128,H256,H512,H768; "
                f"observed {len(gestures)} gesture(s)"
            )

    width_sweep = _evaluate_sweep("width", buckets["w"])
    height_sweep = _evaluate_sweep("height", buckets["h"])
    passed = width_sweep["ok"] and height_sweep["ok"]

    if passed:
        reason = (
            f"ok ({grouping}): width and height sweeps are non-decreasing "
            "(axis swap/halving tolerated)"
        )
    else:
        parts = []
        if not width_sweep["ok"]:
            parts.append(width_sweep["reason"])
        if not height_sweep["ok"]:
            parts.append(height_sweep["reason"])
        if unparsed_tags:
            parts.append(f"ignored unparsable size tags: {sorted(unparsed_tags)}")
        if fallback_note:
            parts.append(fallback_note)
        reason = "; ".join(parts)

    major_capable = (
        width_sweep["major_monotonic"] and height_sweep["major_monotonic"]
        and (width_sweep["major_varies"] or height_sweep["major_varies"])
    )
    minor_capable = (
        width_sweep["minor_monotonic"] and height_sweep["minor_monotonic"]
        and (width_sweep["minor_varies"] or height_sweep["minor_varies"])
    )
    size_capable = (
        width_sweep["size_monotonic"] and height_sweep["size_monotonic"]
        and (width_sweep["size_varies"] or height_sweep["size_varies"])
    )

    return {
        "passed": passed,
        "reason": reason,
        "grouping": grouping,
        "width_sweep": width_sweep,
        "height_sweep": height_sweep,
        "capabilities": {
            "touch_major": major_capable,
            "touch_minor": minor_capable,
            "size": size_capable,
        },
    }


# ---------------------------------------------------------------------------------------------
# M2: read vs fling coast displacement
# ---------------------------------------------------------------------------------------------


def _coast_numbers(values: Iterable[Any], name: str) -> list[float]:
    result: list[float] = []
    for value in values:
        if not _is_number(value):
            raise ValueError(f"{name} sample is not a finite number: {value!r}")
        result.append(abs(float(value)))
    return result


def _coast_summary(values: list[float]) -> dict:
    return {
        "n": len(values),
        "median": statistics.median(values) if values else None,
        "min": min(values) if values else None,
        "max": max(values) if values else None,
        "samples": list(values),
    }


def _coast_sample_pairs(
    values: Iterable[Any],
    explicit_scroll_deltas: Iterable[Any] | None,
    name: str,
) -> tuple[list[float], list[float] | None, str]:
    """Split coast input into |coast_delta_px| and |gesture_scroll_delta_px| lists.

    Accepts either probe `coast` event dicts (carrying both fields) or bare numeric
    `coast_delta_px` values for backward compatibility. When bare numbers are used, real
    scrolling can only be proven through explicit `*_scroll_deltas`.
    """
    items = list(values)
    coasts: list[float] = []
    dict_scrolls: list[float] = []
    dict_count = 0
    numeric_count = 0
    missing_gesture = 0

    for item in items:
        if isinstance(item, dict):
            dict_count += 1
            coast = item.get("coast_delta_px")
            if not _is_number(coast):
                raise ValueError(
                    f"{name} coast event has missing/non-finite coast_delta_px: {coast!r}"
                )
            coasts.append(abs(float(coast)))
            gesture = item.get("gesture_scroll_delta_px")
            if gesture is None:
                missing_gesture += 1
                continue
            if not _is_number(gesture):
                raise ValueError(
                    f"{name} coast event has non-finite gesture_scroll_delta_px: {gesture!r}"
                )
            dict_scrolls.append(abs(float(gesture)))
        else:
            numeric_count += 1
            if not _is_number(item):
                raise ValueError(
                    f"{name} sample is neither a finite number nor a coast event dict: {item!r}"
                )
            coasts.append(abs(float(item)))

    if dict_count and numeric_count:
        raise ValueError(f"{name} samples must not mix coast event dicts and bare numbers")

    if explicit_scroll_deltas is not None:
        scrolls: list[float] | None = _coast_numbers(
            explicit_scroll_deltas, f"{name}_scroll_delta"
        )
        source = "explicit_scroll_deltas"
    elif dict_count:
        if missing_gesture:
            raise ValueError(
                f"{name} coast event(s) missing finite gesture_scroll_delta_px; "
                f"pass {name}_scroll_deltas explicitly to prove real scrolling"
            )
        scrolls = dict_scrolls
        source = "event_gesture_scroll_delta_px"
    else:
        scrolls = None
        source = "none"

    return coasts, scrolls, source


def verify_read_vs_fling(
    read_samples: Iterable[Any],
    fling_samples: Iterable[Any],
    *,
    read_scroll_deltas: Iterable[Any] | None = None,
    fling_scroll_deltas: Iterable[Any] | None = None,
) -> dict:
    """Verify read vs fling scroll behavior using gesture scroll and post-UP coast.

    `read_samples` / `fling_samples` accept either probe `coast` event dicts (each carrying
    `gesture_scroll_delta_px` = real scroll during DOWN->UP and `coast_delta_px` = additional
    scroll during the 300 ms after UP) or bare `coast_delta_px` numbers for backward
    compatibility (optionally paired with `read_scroll_deltas` / `fling_scroll_deltas`).
    All deltas are compared by absolute magnitude.

    A real read gesture scrolls during the gesture and stops on UP (`coast_delta_px == 0`),
    while a fling keeps coasting (`coast_delta_px > 0`). Therefore:
      - both groups need real gesture scrolling: median(|gesture_scroll_delta_px|) > 0
      - median(fling coast) > median(read coast) strictly, with median(read coast) >= 0
    When no gesture-scroll evidence is supplied (legacy bare numbers without
    `*_scroll_deltas`), both coast medians must be > 0 because stopping cannot be proven.
    """
    read, read_scrolls, read_source = _coast_sample_pairs(
        read_samples, read_scroll_deltas, "read"
    )
    fling, fling_scrolls, fling_source = _coast_sample_pairs(
        fling_samples, fling_scroll_deltas, "fling"
    )

    read_coast_summary = _coast_summary(read)
    fling_coast_summary = _coast_summary(fling)
    read_scroll_summary = (
        _coast_summary(read_scrolls) if read_scrolls is not None else None
    )
    fling_scroll_summary = (
        _coast_summary(fling_scrolls) if fling_scrolls is not None else None
    )

    read_summary = dict(read_coast_summary)
    read_summary["coast"] = read_coast_summary
    read_summary["gesture_scroll"] = read_scroll_summary
    read_summary["scroll_source"] = read_source

    fling_summary = dict(fling_coast_summary)
    fling_summary["coast"] = fling_coast_summary
    fling_summary["gesture_scroll"] = fling_scroll_summary
    fling_summary["scroll_source"] = fling_source

    read_median = read_coast_summary["median"]
    fling_median = fling_coast_summary["median"]
    diff = (
        float(fling_median) - float(read_median)
        if read_median is not None and fling_median is not None
        else None
    )

    if not read or not fling:
        passed = False
        missing = [name for name, values in (("read", read), ("fling", fling)) if not values]
        reason = f"no coast samples for: {', '.join(missing)}"
    else:
        assert read_median is not None and fling_median is not None and diff is not None
        if read_scrolls is not None or fling_scrolls is not None:
            missing_scroll = [
                name for name, values in (("read", read_scrolls), ("fling", fling_scrolls))
                if values is None
            ]
            if missing_scroll:
                passed = False
                reason = (
                    f"gesture scroll samples missing for: {', '.join(missing_scroll)}; "
                    "pass coast events with gesture_scroll_delta_px or explicit scroll deltas"
                )
            else:
                assert read_scroll_summary is not None and fling_scroll_summary is not None
                read_scroll_median = read_scroll_summary["median"]
                fling_scroll_median = fling_scroll_summary["median"]
                if (
                    read_scroll_median is None or fling_scroll_median is None
                    or read_scroll_median <= 0.0 or fling_scroll_median <= 0.0
                ):
                    passed = False
                    reason = (
                        "real gesture scroll required in both groups: "
                        f"median |gesture_scroll_delta_px| read={read_scroll_median!r} px, "
                        f"fling={fling_scroll_median!r} px"
                    )
                elif read_median < 0.0 or not (fling_median > read_median):
                    passed = False
                    reason = (
                        f"median fling coast {fling_median:g} px is not greater than median read coast "
                        f"{read_median:g} px"
                    )
                else:
                    passed = True
                    reason = (
                        f"ok: median fling coast {fling_median:g} px > median read coast "
                        f"{read_median:g} px (diff {diff:g} px); gesture scroll medians "
                        f"read={read_scroll_median:g} px, fling={fling_scroll_median:g} px"
                    )
        elif read_median <= 0.0 or fling_median <= 0.0:
            passed = False
            reason = (
                "real displacement required in both groups without gesture_scroll_delta_px: "
                f"read coast median={read_median:g} px, fling coast median={fling_median:g} px; "
                "pass coast events with gesture_scroll_delta_px or read_scroll_deltas/"
                "fling_scroll_deltas so a stopped read (coast=0) can be proven to have scrolled"
            )
        elif not (fling_median > read_median):
            passed = False
            reason = (
                f"median fling coast {fling_median:g} px is not greater than median read coast "
                f"{read_median:g} px"
            )
        else:
            passed = True
            reason = (
                f"ok: median fling coast {fling_median:g} px > median read coast "
                f"{read_median:g} px (diff {diff:g} px)"
            )

    return {
        "passed": passed,
        "reason": reason,
        "read": read_summary,
        "fling": fling_summary,
        "median_diff_px": diff,
    }


# ---------------------------------------------------------------------------------------------
# M3: text delivery
# ---------------------------------------------------------------------------------------------


def _first_mismatch(expected: str, observed: str) -> int | None:
    limit = min(len(expected), len(observed))
    for i in range(limit):
        if expected[i] != observed[i]:
            return i
    if len(expected) != len(observed):
        return limit
    return None


def _validate_expected_count(value: Any, name: str, *, allow_none: bool) -> int | None:
    if value is None and allow_none:
        return None
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        suffix = " or None" if allow_none else ""
        raise ValueError(f"{name} must be a non-negative int{suffix}, got {value!r}")
    return value


def verify_text_delivery(
    events: Iterable[dict],
    expected_text: str,
    *,
    expected_paste_count: int = 1,
    expected_enter_count: int | None = None,
    expected_submit_count: int | None = None,
) -> dict:
    """Verify the receiving EditText got the exact Unicode text and expected key counts.

    Uses the last `text` event emitted by the probe (actual EditText content, utf8_bytes,
    paste_count, enter_count, submit_count). Checks:
      - paste_count == expected_paste_count (default 1; pass 0 for pure ASCII direct input)
      - observed text == expected_text as exact Unicode code point sequence (no NFC/NFD
        normalisation, no trim)
      - recorded utf8_bytes matches the observed text's UTF-8 byte length
      - when `expected_enter_count` is given, enter_count must be present and equal
      - when `expected_submit_count` is given, submit_count must be present and equal
    """
    if not isinstance(expected_text, str):
        raise ValueError(f"expected_text must be str, got {type(expected_text).__name__}")
    expected_paste = _validate_expected_count(
        expected_paste_count, "expected_paste_count", allow_none=False
    )
    assert expected_paste is not None
    expected_enter = _validate_expected_count(
        expected_enter_count, "expected_enter_count", allow_none=True
    )
    expected_submit = _validate_expected_count(
        expected_submit_count, "expected_submit_count", allow_none=True
    )

    carriers = [
        (index, ev) for index, ev in enumerate(events)
        if isinstance(ev, dict) and ev.get("kind") == "text" and isinstance(ev.get("text"), str)
    ]
    if not carriers:
        carriers = [
            (index, ev) for index, ev in enumerate(events)
            if isinstance(ev, dict) and isinstance(ev.get("edit_text"), str)
        ]

    expected_bytes = len(expected_text.encode("utf-8"))
    if not carriers:
        return {
            "passed": False,
            "reason": "no text state event (kind='text') found in probe log",
            "paste_count": None,
            "exact_match": False,
            "expected_text": expected_text,
            "observed_text": None,
            "expected_utf8_bytes": expected_bytes,
            "observed_utf8_bytes": None,
            "reported_utf8_bytes": None,
            "utf8_bytes_ok": False,
            "enter_count": None,
            "submit_count": None,
            "expected_paste_count": expected_paste,
            "expected_enter_count": expected_enter,
            "expected_submit_count": expected_submit,
            "paste_count_ok": False,
            "enter_count_ok": None if expected_enter is None else False,
            "submit_count_ok": None if expected_submit is None else False,
            "event_index": None,
            "first_mismatch_index": None,
        }

    event_index, carrier = carriers[-1]
    observed = carrier.get("text") if isinstance(carrier.get("text"), str) else carrier.get("edit_text")
    assert isinstance(observed, str)
    observed_bytes = len(observed.encode("utf-8"))
    reported_bytes = carrier.get("utf8_bytes")
    utf8_bytes_ok = _is_number(reported_bytes) and int(reported_bytes) == observed_bytes
    paste_count_raw = carrier.get("paste_count")
    paste_count_value = int(paste_count_raw) if _is_number(paste_count_raw) else None
    enter_count_raw = carrier.get("enter_count")
    enter_count_value = int(enter_count_raw) if _is_number(enter_count_raw) else None
    submit_count_raw = carrier.get("submit_count")
    submit_count_value = int(submit_count_raw) if _is_number(submit_count_raw) else None

    paste_count_ok = paste_count_value is not None and paste_count_value == expected_paste
    enter_count_ok = (
        None if expected_enter is None
        else enter_count_value is not None and enter_count_value == expected_enter
    )
    submit_count_ok = (
        None if expected_submit is None
        else submit_count_value is not None and submit_count_value == expected_submit
    )
    exact = observed == expected_text
    mismatch_index = None if exact else _first_mismatch(expected_text, observed)

    if paste_count_value is None:
        passed = False
        reason = "paste_count missing from text event"
    elif paste_count_value != expected_paste:
        passed = False
        if expected_paste == 1:
            reason = f"expected exactly 1 paste, observed paste_count={paste_count_value}"
        else:
            reason = (
                f"expected paste_count={expected_paste}, observed paste_count={paste_count_value}"
            )
    elif not exact:
        passed = False
        reason = (
            f"text mismatch at char index {mismatch_index}: expected {len(expected_text)} chars/"
            f"{expected_bytes} B, observed {len(observed)} chars/{observed_bytes} B"
        )
    elif not utf8_bytes_ok:
        passed = False
        reason = (
            f"recorded utf8_bytes={reported_bytes!r} disagrees with observed text "
            f"({observed_bytes} B)"
        )
    elif enter_count_ok is False:
        passed = False
        if enter_count_value is None:
            reason = f"enter_count missing from text event (expected {expected_enter})"
        else:
            reason = (
                f"expected enter_count={expected_enter}, observed enter_count={enter_count_value}"
            )
    elif submit_count_ok is False:
        passed = False
        if submit_count_value is None:
            reason = f"submit_count missing from text event (expected {expected_submit})"
        else:
            reason = (
                f"expected submit_count={expected_submit}, "
                f"observed submit_count={submit_count_value}"
            )
    else:
        passed = True
        paste_phrase = "pasted once" if expected_paste == 1 else f"paste_count={expected_paste}"
        extra_parts = []
        if expected_enter is not None:
            extra_parts.append(f"enter_count={enter_count_value}")
        if expected_submit is not None:
            extra_parts.append(f"submit_count={submit_count_value}")
        extra = f", {', '.join(extra_parts)}" if extra_parts else ""
        reason = (
            f"ok: {paste_phrase}, exact Unicode sequence ({len(observed)} chars, "
            f"{observed_bytes} UTF-8 bytes){extra}"
        )

    return {
        "passed": passed,
        "reason": reason,
        "paste_count": paste_count_value,
        "exact_match": exact,
        "expected_text": expected_text,
        "observed_text": observed,
        "expected_utf8_bytes": expected_bytes,
        "observed_utf8_bytes": observed_bytes,
        "reported_utf8_bytes": reported_bytes,
        "utf8_bytes_ok": utf8_bytes_ok,
        "enter_count": carrier.get("enter_count"),
        "submit_count": carrier.get("submit_count"),
        "expected_paste_count": expected_paste,
        "expected_enter_count": expected_enter,
        "expected_submit_count": expected_submit,
        "paste_count_ok": paste_count_ok,
        "enter_count_ok": enter_count_ok,
        "submit_count_ok": submit_count_ok,
        "event_index": event_index,
        "first_mismatch_index": mismatch_index,
    }


# ---------------------------------------------------------------------------------------------
# Self-test
# ---------------------------------------------------------------------------------------------


def _pointer(
    x: float,
    y: float,
    *,
    pointer_id: int = 0,
    pressure: float = 1.0,
    touch_major: float = 1.0,
    touch_minor: float = 1.0,
    size: float = 1.0,
    tool_type: int = 1,
) -> dict:
    return {
        "pointerId": pointer_id,
        "x": x,
        "y": y,
        "rawX": x,
        "rawY": y,
        "pressure": pressure,
        "touchMajor": touch_major,
        "touchMinor": touch_minor,
        "size": size,
        "toolType": tool_type,
    }


def _touch(
    action: int,
    pointers: list[dict],
    *,
    event_time: int = 1000,
    down_time: int = 1000,
    device_id: int = 7,
    source: int = 4098,
    display_id: int = 0,
    action_index: int = 0,
    rotation_deg: int = 0,
    pressure_level: int | None = None,
    size_tag: str | None = None,
    history: list[dict] | None = None,
) -> dict:
    return {
        "kind": "touch",
        "ts_wall_ms": 1700000000000 + event_time,
        "deviceId": device_id,
        "source": source,
        "displayId": display_id,
        "actionMasked": action,
        "actionIndex": action_index,
        "downTime": down_time,
        "eventTime": event_time,
        "pointerCount": len(pointers),
        "rotation_deg": rotation_deg,
        "pressure_level": pressure_level,
        "size_tag": size_tag,
        "pointers": pointers,
        "history": history or [],
    }


def _text(
    text: str,
    *,
    paste_count: int = 1,
    enter_count: int = 0,
    submit_count: int = 0,
    report_utf8_bytes: int | None = None,
    reason: str = "paste",
) -> dict:
    utf8_bytes = len(text.encode("utf-8")) if report_utf8_bytes is None else report_utf8_bytes
    return {
        "kind": "text",
        "ts_wall_ms": 1700000000000,
        "frame_seq": 12,
        "reason": reason,
        "text": text,
        "utf8_bytes": utf8_bytes,
        "char_count": len(text),
        "code_point_count": len(text),
        "paste_count": paste_count,
        "enter_count": enter_count,
        "submit_count": submit_count,
        "pressure_level": None,
        "size_tag": None,
    }


def _coast(coast_delta_px: float, gesture_scroll_delta_px: float, *, gesture_id: int = 1) -> dict:
    return {
        "kind": "coast",
        "ts_wall_ms": 1700000000000 + gesture_id,
        "gesture_id": gesture_id,
        "actionMasked": 1,
        "downTime": 1000000 + gesture_id * 100,
        "up_event_time": 1000050 + gesture_id * 100,
        "elapsed_ms": 300,
        "scroll_y_at_down": 1000 - gesture_scroll_delta_px,
        "scroll_y_at_up": 1000,
        "scroll_y_after_300ms": 1000 + coast_delta_px,
        "coast_delta_px": coast_delta_px,
        "gesture_scroll_delta_px": gesture_scroll_delta_px,
        "pressure_level": None,
        "size_tag": None,
        "frame_seq": gesture_id,
    }


def _build_nine_targets() -> list[tuple[float, float]]:
    width, height = 1080.0, 2400.0
    return [
        (width * fx, height * fy)
        for fy in (0.1, 0.5, 0.9)
        for fx in (0.1, 0.5, 0.9)
    ]


def _build_nine_events(targets: list[tuple[float, float]], offsets: list[tuple[float, float]] | None = None) -> list[dict]:
    events: list[dict] = []
    for i, (tx, ty) in enumerate(targets):
        dx, dy = (0.0, 0.0) if offsets is None else offsets[i]
        ax, ay = tx + dx, ty + dy
        events.append(_touch(0, [_pointer(ax, ay)], event_time=1000 + i * 100, down_time=1000 + i * 100))
        events.append(_touch(1, [_pointer(ax, ay, pressure=0.0)], event_time=1050 + i * 100, down_time=1000 + i * 100))
    return events


def _build_pressure_events(
    levels: Sequence[int],
    *,
    per_level: int = 10,
    constant: float | None = None,
    skip_levels: Iterable[int] = (),
    reverse: bool = False,
) -> list[dict]:
    skipped = set(skip_levels)
    events: list[dict] = []
    t = 1000
    for level in levels:
        if level in skipped:
            continue
        normalized = (1024 - level) / 1024.0 if reverse else level / 1024.0
        pressure = normalized if constant is None else constant
        for _ in range(per_level):
            down = t
            events.append(_touch(0, [_pointer(500.0, 1200.0, pressure=pressure)], event_time=t,
                                 down_time=down, pressure_level=level))
            t += 8
            history = [{"eventTime": t - 4, "pointers": [_pointer(500.5, 1200.0, pressure=pressure)]}]
            events.append(_touch(2, [_pointer(501.0, 1200.0, pressure=pressure)], event_time=t,
                                 down_time=down, pressure_level=level, history=history))
            t += 8
            events.append(_touch(1, [_pointer(501.0, 1200.0, pressure=0.0)], event_time=t,
                                 down_time=down, pressure_level=level))
            t += 60
    return events


def _build_extent_events(
    *,
    swap_axes: bool = False,
    halve: bool = False,
    constant: float | None = None,
    only_major: bool = False,
    break_tag: str | None = None,
) -> list[dict]:
    events: list[dict] = []
    t = 1000

    def emit(tag: str, width: int, height: int) -> None:
        nonlocal t
        if constant is not None:
            major = constant
            minor = constant
        else:
            big = float(max(width, height))
            small = float(min(width, height))
            if swap_axes:
                big, small = small, big
            major, minor = big, small
            if only_major:
                minor = 0.0
            if halve:
                major, minor = major / 2.0, minor / 2.0
        if break_tag == tag:
            major = 1.0
        for _ in range(4):
            down = t
            events.append(_touch(0, [_pointer(400.0, 800.0, touch_major=major, touch_minor=minor,
                                             size=max(major, minor))],
                                 event_time=t, down_time=down, size_tag=tag))
            t += 8
            events.append(_touch(1, [_pointer(400.0, 800.0, pressure=0.0, touch_major=major,
                                             touch_minor=minor)],
                                 event_time=t, down_time=down, size_tag=tag))
            t += 60

    for width in (128, 256, 512, 768):
        emit(f"W{width}", width, 384)
    for height in (128, 256, 512, 768):
        emit(f"H{height}", 384, height)
    return events


def _self_test() -> int:
    use_color = sys.stdout.isatty()
    failures: list[str] = []

    def paint(text: str, ok: bool) -> str:
        if not use_color:
            return text
        return f"\033[{'32' if ok else '31'}m{text}\033[0m"

    def check(name: str, result: dict, expect_pass: bool, extra_ok: bool = True) -> None:
        behavior_ok = result.get("passed") is expect_pass and extra_ok
        state = "GREEN" if result.get("passed") else "RED"
        line = f"{'[ok]' if behavior_ok else '[FAIL]'} {name}: {paint(state, bool(result.get('passed')))} — {result.get('reason')}"
        print(line)
        if not behavior_ok:
            failures.append(name)

    # --- parse_jsonl ------------------------------------------------------------------
    good_lines = [
        json.dumps(_touch(0, [_pointer(1.5, 2.5)])),
        "",
        json.dumps(_text("abc")),
    ]
    parsed = parse_jsonl(good_lines)
    parse_ok = len(parsed) == 2 and parsed[0]["deviceId"] == 7 and parsed[1]["text"] == "abc"
    parsed_blob = parse_jsonl("\n".join(good_lines) + "\n")
    parse_blob_ok = len(parsed_blob) == 2
    bad_json_ok = False
    try:
        parse_jsonl(["{not json"])
    except ValueError as exc:
        bad_json_ok = "line 1" in str(exc)
    bad_shape_ok = False
    try:
        parse_jsonl(["[1, 2, 3]"])
    except ValueError as exc:
        bad_shape_ok = "expected a JSON object" in str(exc)
    parse_case_ok = parse_ok and parse_blob_ok and bad_json_ok and bad_shape_ok
    print(f"{'[ok]' if parse_case_ok else '[FAIL]'} parse_jsonl: positive, blob, malformed-line and non-object rejection")
    if not parse_case_ok:
        failures.append("parse_jsonl")

    # --- nine-point accuracy ----------------------------------------------------------
    targets = _build_nine_targets()
    tol = 2.0
    # Positive: small sub-pixel noise within 1 logical px + one quantization step.
    offsets_ok = [(0.4, -0.3), (-0.5, 0.2), (0.3, 0.6), (0.1, -0.4), (0.0, 0.0),
                  (-0.2, 0.5), (0.6, 0.1), (-0.3, -0.2), (0.2, 0.4)]
    res = verify_nine_point_accuracy(_build_nine_events(targets, offsets_ok), targets, tol)
    check("nine_point positive within tolerance", res, True, res["down_count"] == 9 and len(res["points"]) == 9
          and res["max_e_inf_px"] is not None and res["max_e_inf_px"] <= tol)

    # Negative: one point 4 px off in x with tolerance 2.0 -> must turn RED.
    offsets_bad = list(offsets_ok)
    offsets_bad[4] = (4.0, 0.0)
    res = verify_nine_point_accuracy(_build_nine_events(targets, offsets_bad), targets, tol)
    check("nine_point off_tolerance=4px", res, False,
          res["max_e_inf_px"] is not None and abs(res["max_e_inf_px"] - 4.0) < 1e-9
          and res["points"][4]["passed"] is False)

    # Negative: missing DOWN (one tap did not arrive) -> must turn RED.
    short_events = _build_nine_events(targets, offsets_ok)[:-2]
    res = verify_nine_point_accuracy(short_events, targets, tol)
    check("nine_point missing_touch", res, False, res["down_count"] == 8)

    # Negative: extra unwanted DOWN (point fired twice) -> must turn RED.
    extra_events = _build_nine_events(targets, offsets_ok)
    extra_events.append(_touch(0, [_pointer(targets[0][0], targets[0][1])], event_time=9999, down_time=9999))
    res = verify_nine_point_accuracy(extra_events, targets, tol)
    check("nine_point extra_touch", res, False, res["down_count"] == 10)

    # Device filter: mode-switch taps on another deviceId are ignored when device_id is given.
    other = [_touch(0, [_pointer(10.0, 10.0)], device_id=3, event_time=5, down_time=5)]
    res = verify_nine_point_accuracy(other + _build_nine_events(targets, offsets_ok), targets, tol, device_id=7)
    check("nine_point device_id filter", res, True, res["down_count"] == 9)

    # --- pressure monotonicity --------------------------------------------------------
    levels = [128, 256, 512, 768, 1023]
    res = verify_pressure_monotonicity(_build_pressure_events(levels), levels)
    expected_medians = [lvl / 1024.0 for lvl in levels]
    check("pressure positive 5 levels", res, True,
          res["missing_levels"] == [] and len(res["medians"]) == 5
          and all(abs(a - b) < 1e-9 for a, b in zip(res["medians"], expected_medians)))

    # Negative: constant pressure 1.0 -> must turn RED.
    res = verify_pressure_monotonicity(_build_pressure_events(levels, constant=1.0), levels)
    check("pressure constant_1.0", res, False, res["missing_levels"] == [])

    # Negative: one level never received -> must turn RED and its median must be None, not 0.
    res = verify_pressure_monotonicity(_build_pressure_events(levels, skip_levels=[768]), levels)
    check("pressure missing_level_768", res, False,
          res["missing_levels"] == [768] and res["medians"][3] is None
          and res["per_level"][3]["samples"] == 0 and res["per_level"][3]["median"] is None)

    # Negative: pressure decreasing across levels -> must turn RED.
    res = verify_pressure_monotonicity(_build_pressure_events(levels, reverse=True), levels)
    check("pressure decreasing_across_levels", res, False,
          res["missing_levels"] == [] and res["medians"][0] > res["medians"][-1])

    # Fallback without pressure_level tags: observed pressures are grouped by nearest
    # expected normalized level. Positive passes; constant 1.0 still turns RED (missing bins).
    untagged_ok = [dict(ev, pressure_level=None) for ev in _build_pressure_events(levels)]
    res = verify_pressure_monotonicity(untagged_ok, levels)
    check("pressure untagged fallback positive", res, True,
          res["grouping"] == "observed_nearest_expected" and res["missing_levels"] == [])
    untagged_const = [dict(ev, pressure_level=None) for ev in _build_pressure_events(levels, constant=1.0)]
    res = verify_pressure_monotonicity(untagged_const, levels)
    check("pressure untagged fallback constant_1.0", res, False,
          res["grouping"] == "observed_nearest_expected" and len(res["missing_levels"]) == 4)

    # --- contact extent monotonicity --------------------------------------------------
    res = verify_contact_extent_monotonicity(_build_extent_events())
    check("extent positive standard mapping", res, True,
          res["capabilities"]["touch_major"] and res["capabilities"]["touch_minor"])

    res = verify_contact_extent_monotonicity(_build_extent_events(swap_axes=True))
    check("extent positive swapped axes (driver rotation swap)", res, True,
          res["capabilities"]["touch_major"] and res["capabilities"]["touch_minor"])

    res = verify_contact_extent_monotonicity(_build_extent_events(halve=True))
    check("extent positive halved values", res, True,
          res["capabilities"]["touch_major"] and res["capabilities"]["touch_minor"])

    res = verify_contact_extent_monotonicity(_build_extent_events(only_major=True))
    check("extent only touchMajor visible -> pass but minor capability False", res, True,
          res["capabilities"]["touch_major"] is True and res["capabilities"]["touch_minor"] is False)

    # Negative: constant 1.0 for both major and minor -> must turn RED.
    res = verify_contact_extent_monotonicity(_build_extent_events(constant=1.0))
    check("extent constant_1.0", res, False,
          res["width_sweep"]["ok"] is False and res["height_sweep"]["ok"] is False)

    # Negative: non-monotonic break in width sweep (W512 collapses to 1.0) -> must turn RED.
    res = verify_contact_extent_monotonicity(_build_extent_events(break_tag="W512"))
    check("extent non_monotonic W512", res, False, res["width_sweep"]["ok"] is False)

    # Negative: no touch events at all -> must turn RED.
    res = verify_contact_extent_monotonicity([])
    check("extent no_samples", res, False,
          res["width_sweep"]["ok"] is False and res["height_sweep"]["ok"] is False)

    # Fallback without size tags: gestures split chronologically into the standard 8 chunks.
    untagged_extent = [dict(ev, size_tag=None) for ev in _build_extent_events()]
    res = verify_contact_extent_monotonicity(untagged_extent)
    check("extent untagged fallback positive", res, True,
          res["grouping"] == "chronological_gesture_order"
          and res["capabilities"]["touch_major"] and res["capabilities"]["touch_minor"])
    untagged_bad = [dict(ev, size_tag=None) for ev in _build_extent_events(constant=1.0)]
    res = verify_contact_extent_monotonicity(untagged_bad)
    check("extent untagged fallback constant_1.0", res, False,
          res["grouping"] == "chronological_gesture_order")
    # Untagged log with a missing gesture (31 of 32) cannot be split into 8 conditions -> RED.
    res = verify_contact_extent_monotonicity(untagged_extent[:-2])
    check("extent untagged fallback misaligned gesture count", res, False,
          "multiple of 8" in res["reason"])

    # --- read vs fling ----------------------------------------------------------------
    read_coasts = [2.0, 3.0, 1.0, 4.0, 2.0, 3.0, 2.0, 5.0, 1.0, 3.0]
    fling_coasts = [80.0, 95.0, 70.0, 110.0, 88.0, 92.0, 76.0, 84.0, 105.0, 90.0]
    res = verify_read_vs_fling(read_coasts, fling_coasts)
    check("fling positive > read with real displacement", res, True,
          res["read"]["median"] == 2.5 and res["fling"]["median"] == 89.0
          and res["read"]["coast"]["median"] == 2.5 and res["fling"]["coast"]["median"] == 89.0
          and res["read"]["gesture_scroll"] is None and res["fling"]["gesture_scroll"] is None)

    # Negative: fling median <= read median -> must turn RED.
    res = verify_read_vs_fling([10.0, 12.0, 11.0, 13.0, 12.0], [5.0, 6.0, 7.0, 6.0, 6.0])
    check("fling_le_read reversed", res, False, res["median_diff_px"] < 0)

    res = verify_read_vs_fling([10.0, 12.0, 11.0, 13.0, 12.0], [11.0, 12.0, 12.0, 12.0, 13.0])
    check("fling_le_read equal median", res, False, res["median_diff_px"] == 0.0)

    # Negative: read coast is zero (no real displacement) -> must turn RED.
    res = verify_read_vs_fling([0.0, 0.0, 0.0, 0.0], [80.0, 90.0, 100.0])
    check("read_zero_displacement", res, False, res["read"]["median"] == 0.0)

    # Negative: empty sample list -> must turn RED.
    res = verify_read_vs_fling([], [80.0, 90.0])
    check("fling_empty_samples", res, False, res["read"]["median"] is None)

    # Probe coast event dicts carry both fields. A real read scrolls during DOWN->UP
    # (gesture_scroll_delta_px=320) and stops on UP (coast_delta_px=0); a fling keeps
    # coasting 90 px after UP. Read median coast 0.0 is valid and must pass GREEN.
    read_events = [_coast(0, 320, gesture_id=i) for i in range(20)]
    fling_events = [_coast(90, 300, gesture_id=100 + i) for i in range(20)]
    res = verify_read_vs_fling(read_events, fling_events)
    check("fling positive read scrolled_then_stopped vs fling coast", res, True,
          res["read"]["median"] == 0.0 and res["read"]["gesture_scroll"]["median"] == 320.0
          and res["fling"]["median"] == 90.0
          and res["fling"]["gesture_scroll"]["median"] == 300.0)

    # Same evidence via bare coast numbers plus explicit gesture scroll deltas.
    res = verify_read_vs_fling([0.0] * 20, [90.0] * 20,
                               read_scroll_deltas=[320.0] * 20,
                               fling_scroll_deltas=[320.0] * 20)
    check("fling positive numeric with explicit scroll deltas", res, True,
          res["read"]["median"] == 0.0 and res["fling"]["median"] == 90.0
          and res["read"]["gesture_scroll"]["median"] == 320.0
          and res["fling"]["gesture_scroll"]["median"] == 320.0)

    # Signed deltas (upward drag) are compared by absolute magnitude.
    res = verify_read_vs_fling(
        [_coast(0, -320, gesture_id=i) for i in range(20)],
        [_coast(-90, -300, gesture_id=100 + i) for i in range(20)],
    )
    check("fling positive signed deltas use abs", res, True,
          res["read"]["median"] == 0.0 and res["fling"]["median"] == 90.0
          and res["fling"]["gesture_scroll"]["median"] == 300.0)

    # Negative: read never scrolled during the gesture (gesture_scroll_delta_px=0) even
    # though its coast differs from fling -> must turn RED.
    res = verify_read_vs_fling(
        [_coast(2, 0, gesture_id=i) for i in range(20)],
        fling_events,
    )
    check("read_no_gesture_scroll", res, False,
          res["read"]["gesture_scroll"]["median"] == 0.0
          and res["fling"]["median"] == 90.0)

    # Negative: fling never scrolled during the gesture (gesture_scroll_delta_px=0) -> RED.
    res = verify_read_vs_fling(
        read_events,
        [_coast(90, 0, gesture_id=100 + i) for i in range(20)],
    )
    check("fling_no_gesture_scroll", res, False,
          res["fling"]["gesture_scroll"]["median"] == 0.0)

    # Negative: bare numeric zero coast without scroll-delta evidence cannot prove a
    # stopped read actually moved -> RED with guidance to pass scroll deltas.
    res = verify_read_vs_fling([0.0] * 20, [90.0] * 20)
    check("read_zero_coast_without_scroll_evidence", res, False,
          res["read"]["median"] == 0.0
          and "gesture_scroll_delta_px" in res["reason"])

    # --- text delivery -----------------------------------------------------------------
    sample_text = "中文 A\U0001f642e\u0301\tline1\nline2 %s"
    res = verify_text_delivery([_text("中文 A\U0001f642e\u0301\tline1", paste_count=1, reason="edit"),
                                _text(sample_text, paste_count=1, enter_count=1, submit_count=1)],
                               sample_text)
    check("text positive paste once exact Unicode", res, True,
          res["paste_count"] == 1 and res["exact_match"] is True and res["utf8_bytes_ok"] is True
          and res["observed_utf8_bytes"] == len(sample_text.encode("utf-8"))
          and res["enter_count_ok"] is None and res["submit_count_ok"] is None)

    # Negative: duplicate paste (paste_count=2) -> must turn RED.
    res = verify_text_delivery([_text(sample_text + sample_text, paste_count=2)], sample_text)
    check("text duplicate_paste", res, False, res["paste_count"] == 2 and res["exact_match"] is False)

    # Negative: duplicate paste that still ends with exact text (user deleted the copy) -> RED.
    res = verify_text_delivery([_text(sample_text, paste_count=2)], sample_text)
    check("text duplicate_paste_with_exact_text", res, False, res["paste_count"] == 2)

    # Negative: NFC/NFD normalisation difference must not be accepted (e + U+0301 vs é).
    res = verify_text_delivery([_text("中文 A\U0001f642\u00e9\tline1\nline2 %s", paste_count=1)], sample_text)
    check("text normalization_mismatch", res, False, res["exact_match"] is False)

    # Negative: no paste at all (typed instead) -> must turn RED.
    res = verify_text_delivery([_text(sample_text, paste_count=0)], sample_text)
    check("text zero_paste", res, False, res["paste_count"] == 0)

    # Negative: recorded utf8_bytes inconsistent with observed text -> must turn RED.
    res = verify_text_delivery([_text(sample_text, paste_count=1, report_utf8_bytes=999)], sample_text)
    check("text utf8_bytes_mismatch", res, False, res["utf8_bytes_ok"] is False)

    # Negative: no text events in log -> must turn RED.
    res = verify_text_delivery([_touch(0, [_pointer(1.0, 1.0)])], sample_text)
    check("text no_text_events", res, False, res["observed_text"] is None)

    # Pure ASCII direct input: zero paste, exact match, no stray Enter/Submit -> GREEN.
    ascii_text = "hello ASCII 123"
    res = verify_text_delivery(
        [_text(ascii_text, paste_count=0, enter_count=0, submit_count=0, reason="edit")],
        ascii_text,
        expected_paste_count=0,
        expected_enter_count=0,
        expected_submit_count=0,
    )
    check("text ascii direct input positive", res, True,
          res["paste_count"] == 0 and res["exact_match"] is True
          and res["paste_count_ok"] is True and res["enter_count_ok"] is True
          and res["submit_count_ok"] is True)

    # Negative: ASCII direct input took the paste path (paste_count=1) -> RED.
    res = verify_text_delivery(
        [_text(ascii_text, paste_count=1, enter_count=0, submit_count=0)],
        ascii_text,
        expected_paste_count=0,
    )
    check("text ascii direct input wrong paste path", res, False,
          res["paste_count"] == 1 and res["paste_count_ok"] is False
          and "paste_count=0" in res["reason"])

    # Negative: no ACK expected Enter, but receiver observed enter_count=1 -> RED.
    res = verify_text_delivery(
        [_text(ascii_text, paste_count=0, enter_count=1, submit_count=0)],
        ascii_text,
        expected_paste_count=0,
        expected_enter_count=0,
    )
    check("text unexpected_enter_without_ack", res, False,
          res["enter_count_ok"] is False and "enter_count=0" in res["reason"])

    # Positive: submit=true expects one Enter and one Submit -> GREEN.
    res = verify_text_delivery(
        [_text(ascii_text, paste_count=0, enter_count=1, submit_count=1)],
        ascii_text,
        expected_paste_count=0,
        expected_enter_count=1,
        expected_submit_count=1,
    )
    check("text enter submit counts positive", res, True,
          res["enter_count_ok"] is True and res["submit_count_ok"] is True)

    # Negative: submit=true expected Enter, but enter_count=0 observed -> RED.
    res = verify_text_delivery(
        [_text(ascii_text, paste_count=0, enter_count=0, submit_count=1)],
        ascii_text,
        expected_paste_count=0,
        expected_enter_count=1,
        expected_submit_count=1,
    )
    check("text expected_enter_observed_zero", res, False,
          res["enter_count_ok"] is False and "enter_count=1" in res["reason"])

    # Negative: enter_count field missing from the text event even when 0 is expected -> RED.
    missing_enter_ev = _text(ascii_text, paste_count=0, submit_count=0)
    missing_enter_ev.pop("enter_count")
    res = verify_text_delivery(
        [missing_enter_ev],
        ascii_text,
        expected_paste_count=0,
        expected_enter_count=0,
    )
    check("text enter_count_field_missing", res, False,
          res["enter_count_ok"] is False and "enter_count missing" in res["reason"])

    # Negative: submit_count mismatch (expected 1, observed 0) -> RED.
    res = verify_text_delivery(
        [_text(ascii_text, paste_count=0, enter_count=1, submit_count=0)],
        ascii_text,
        expected_paste_count=0,
        expected_enter_count=1,
        expected_submit_count=1,
    )
    check("text submit_count_mismatch", res, False,
          res["submit_count_ok"] is False and "submit_count=1" in res["reason"])

    # Negative: submit_count field missing from log while expected 1 -> RED.
    missing_submit_ev = _text(ascii_text, paste_count=0, enter_count=1)
    missing_submit_ev.pop("submit_count")
    res = verify_text_delivery(
        [missing_submit_ev],
        ascii_text,
        expected_paste_count=0,
        expected_enter_count=1,
        expected_submit_count=1,
    )
    check("text submit_count_field_missing", res, False,
          res["submit_count_ok"] is False and "submit_count missing" in res["reason"])

    if failures:
        print(f"SELF-TEST FAILED: {len(failures)} case(s): {', '.join(failures)}")
        return 1
    print("SELF-TEST OK: all positive and negative cases behaved as expected")
    return 0


def load_jsonl(path: str) -> list[dict]:
    """Read a UTF-8 probe JSONL file from disk and parse it."""
    with open(path, "r", encoding="utf-8") as handle:
        return parse_jsonl(handle)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verifier for Android input probe JSONL (M2/M3/M6). Stdlib only."
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="run built-in positive and negative verification cases",
    )
    args = parser.parse_args(argv)
    if args.self_test:
        return _self_test()
    parser.print_help()
    return 2


if __name__ == "__main__":
    sys.exit(main())
