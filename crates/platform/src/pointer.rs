//! Portable pointer math shared by OS input backends.

/// Maps a physical-pixel screen point onto the 0..=65535 absolute range used by Windows
/// `SendInput` (`MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`) over the virtual desktop
/// `(vx, vy, vw, vh)`. Out-of-range points clamp to the desktop edge.
pub fn to_absolute_65535(x: f64, y: f64, vx: i32, vy: i32, vw: i32, vh: i32) -> (i32, i32) {
    let span = |v: f64, origin: i32, len: i32| -> i32 {
        let len = (len - 1).max(1) as f64;
        let n = ((v - origin as f64) / len).clamp(0.0, 1.0);
        (n * 65535.0).round() as i32
    };
    (span(x, vx, vw), span(y, vy, vh))
}

/// Linearly interpolated points from `a` to `b` (excluding `a`, including `b`).
pub fn lerp_path(a: (f64, f64), b: (f64, f64), steps: usize) -> Vec<(f64, f64)> {
    let steps = steps.max(1);
    (1..=steps)
        .map(|i| {
            let t = i as f64 / steps as f64;
            (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
        })
        .collect()
}

/// True when the pointer has moved more than `threshold_px` from where the agent last put it.
pub fn is_user_takeover(last: (i32, i32), now: (i32, i32), threshold_px: i32) -> bool {
    (now.0 - last.0).abs() > threshold_px || (now.1 - last.1).abs() > threshold_px
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_mapping_hits_corners_and_clamps() {
        assert_eq!(to_absolute_65535(0.0, 0.0, 0, 0, 1920, 1080), (0, 0));
        assert_eq!(to_absolute_65535(1919.0, 1079.0, 0, 0, 1920, 1080), (65535, 65535));
        assert_eq!(to_absolute_65535(-50.0, 9999.0, 0, 0, 1920, 1080), (0, 65535));
    }

    #[test]
    fn absolute_mapping_handles_negative_virtual_origin() {
        // Secondary monitor to the left of primary: virtual desktop starts at x=-1920.
        let (ax, _) = to_absolute_65535(-1920.0, 0.0, -1920, 0, 3840, 1080);
        assert_eq!(ax, 0);
        let (mid, _) = to_absolute_65535(0.0, 0.0, -1920, 0, 3840, 1080);
        assert!((mid - 32768).abs() < 20, "{mid}");
    }

    #[test]
    fn lerp_ends_exactly_at_target() {
        let p = lerp_path((0.0, 0.0), (100.0, 50.0), 10);
        assert_eq!(p.len(), 10);
        assert_eq!(*p.last().unwrap(), (100.0, 50.0));
    }

    #[test]
    fn takeover_threshold_is_strict() {
        assert!(!is_user_takeover((10, 10), (22, 22), 12));
        assert!(is_user_takeover((10, 10), (23, 10), 12));
    }
}
