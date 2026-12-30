#![cfg(all(target_os = "linux", feature = "wayland"))]

#[test]
fn black_wayland_frame_does_not_blame_xwayland() {
    use divekit_desktop::desktop::wayland::WaylandDesktop;
    let mut image = image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 0, 255]));
    let hint = WaylandDesktop::blank_capture_diagnostic(&image).unwrap();
    assert!(hint.contains("monitor") && !hint.contains("XWayland"));
    image.put_pixel(0, 1, image::Rgba([0, 0, 1, 255]));
    assert!(WaylandDesktop::blank_capture_diagnostic(&image).is_none());
}
