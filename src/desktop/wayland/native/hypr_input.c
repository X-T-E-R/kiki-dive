/*
 * Native Hyprland virtual input reference implementation for RustCUA WU-3.1.
 *
 * First-hand source:
 *   C:/CTF/WorkSpaces/analyses/skydive-codex/extracted/repos-external/jarvis-arc/
 *   hypr-cua-mcp/native/hypr-input.c:347-440 (brief range 350-441, widened to
 *   whole-function boundaries so key_press_evdev is not cut mid-function).
 *
 * Scope: key_release_evdev, btn_press_code / btn_release_code,
 * flush_and_roundtrip, and release_all_inputs (reverse-order release plus
 * xkb_state reset so locked modifiers such as CapsLock cannot stay stuck).
 *
 * This file is a standalone reference artifact and is intentionally NOT wired
 * into the root build.rs. Integrating it requires linking against:
 *   - wayland-client
 *   - xkbcommon
 *
 * The surrounding globals and helper functions referenced below (g_display,
 * g_vk, g_vp, g_xkb_state, g_xkb_keymap, g_held_btns, g_held_keys,
 * g_held_btn_count, g_held_key_count, now_ms, is_key_held, is_btn_held,
 * track_key_down, track_key_up, track_btn_down, track_btn_up, sync_modifiers)
 * live in the rest of the upstream file and are not part of this excerpt.
 */

static bool key_press_evdev(uint32_t evdev) {
    if (is_key_held(evdev)) {
        return false;
    }
    zwp_virtual_keyboard_v1_key(g_vk, now_ms(), evdev, WL_KEYBOARD_KEY_STATE_PRESSED);
    track_key_down(evdev);
    xkb_state_update_key(g_xkb_state, evdev + 8, XKB_KEY_DOWN);
    sync_modifiers(false);
    return true;
}

static void key_release_evdev(uint32_t evdev) {
    bool was_held = track_key_up(evdev);
    zwp_virtual_keyboard_v1_key(g_vk, now_ms(), evdev, WL_KEYBOARD_KEY_STATE_RELEASED);
    if (was_held) {
        xkb_state_update_key(g_xkb_state, evdev + 8, XKB_KEY_UP);
        sync_modifiers(false);
    }
}

static void btn_press_code(uint32_t code) {
    if (is_btn_held(code)) {
        return;
    }
    zwlr_virtual_pointer_v1_button(g_vp, now_ms(), code, WL_POINTER_BUTTON_STATE_PRESSED);
    zwlr_virtual_pointer_v1_frame(g_vp);
    track_btn_down(code);
}

static void btn_release_code(uint32_t code) {
    track_btn_up(code);
    zwlr_virtual_pointer_v1_button(g_vp, now_ms(), code, WL_POINTER_BUTTON_STATE_RELEASED);
    zwlr_virtual_pointer_v1_frame(g_vp);
}

static int flush_and_roundtrip(void) {
    if (!g_display) {
        return -1;
    }
    if (wl_display_get_error(g_display) != 0) {
        return -1;
    }
    if (wl_display_flush(g_display) < 0 && errno != EAGAIN) {
        return -1;
    }
    if (wl_display_roundtrip(g_display) < 0) {
        return -1;
    }
    if (wl_display_get_error(g_display) != 0) {
        return -1;
    }
    return 0;
}

static int release_all_inputs(void) {
    if (!g_display || wl_display_get_error(g_display) != 0) {
        g_held_btn_count = 0;
        g_held_key_count = 0;
        return -1;
    }

    while (g_held_btn_count > 0) {
        uint32_t code = g_held_btns[g_held_btn_count - 1];
        g_held_btn_count--;
        if (g_vp) {
            zwlr_virtual_pointer_v1_button(g_vp, now_ms(), code, WL_POINTER_BUTTON_STATE_RELEASED);
            zwlr_virtual_pointer_v1_frame(g_vp);
        }
    }

    while (g_held_key_count > 0) {
        uint32_t evdev = g_held_keys[g_held_key_count - 1];
        g_held_key_count--;
        if (g_vk) {
            zwp_virtual_keyboard_v1_key(g_vk, now_ms(), evdev, WL_KEYBOARD_KEY_STATE_RELEASED);
        }
        if (g_xkb_state) {
            xkb_state_update_key(g_xkb_state, evdev + 8, XKB_KEY_UP);
        }
    }

    /* Reset xkb_state cleanly so locked modifiers (e.g. CapsLock) cannot stay stuck. */
    if (g_xkb_keymap) {
        struct xkb_state *fresh = xkb_state_new(g_xkb_keymap);
        if (fresh) {
            if (g_xkb_state) {
                xkb_state_unref(g_xkb_state);
            }
            g_xkb_state = fresh;
        }
    }
    sync_modifiers(true);
    return flush_and_roundtrip();
}
