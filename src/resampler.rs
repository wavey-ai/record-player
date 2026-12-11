//! Allocation-free interpolation for variable-speed groove playback.
//!
//! Catmull-Rom is responsive at cueing speeds, but aliases badly when one output
//! frame crosses several source frames. Above the transition speed we therefore
//! use a compact Blackman-windowed sinc whose cutoff follows the actual
//! source-frame step. The blend avoids a tonal jump around normal playback.

const MIN_SINC_RADIUS: isize = 12;
const SINC_RADIUS_OUTPUT_FRAMES: f64 = 8.0;
const MAX_SINC_RADIUS: isize = 256;
const RENDERED_CUTOFF: f64 = 0.44;
pub(crate) const BANDLIMIT_BLEND_START: f64 = 1.05;
const BANDLIMIT_BLEND_END: f64 = 1.5;

#[inline]
fn clamped_sample(channel: &[f32], index: isize) -> f64 {
    channel[index.clamp(0, channel.len().saturating_sub(1) as isize) as usize] as f64
}

#[inline]
fn four_neighbors(channel: &[f32], index: isize) -> (f64, f64, f64, f64) {
    let len = channel.len();
    if index >= 1 && (index as usize) + 2 < len {
        let i = index as usize;
        let window = &channel[i - 1..=i + 2];
        (
            f64::from(window[0]),
            f64::from(window[1]),
            f64::from(window[2]),
            f64::from(window[3]),
        )
    } else {
        (
            clamped_sample(channel, index - 1),
            clamped_sample(channel, index),
            clamped_sample(channel, index + 1),
            clamped_sample(channel, index + 2),
        )
    }
}

#[cfg(test)]
fn sinc(value: f64) -> f64 {
    if value.abs() < 1e-9 {
        1.0
    } else {
        let phase = std::f64::consts::PI * value;
        phase.sin() / phase
    }
}

#[inline]
fn cubic(channel: &[f32], position: f64) -> f64 {
    let index = position.floor() as isize;
    let t = position - index as f64;
    let (p0, p1, p2, p3) = four_neighbors(channel, index);
    catmull_rom_sample(p0, p1, p2, p3, t)
}

/// Interpolates one sample from four consecutive values.
#[inline]
pub(crate) fn catmull_rom_sample(p0: f64, p1: f64, p2: f64, p3: f64, t: f64) -> f64 {
    let a = p2 - p0;
    let b = 2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3;
    let c = 3.0 * (p1 - p2) + p3 - p0;
    p1 + 0.5 * t * (a + t * (b + t * c))
}

fn bandlimited(channel: &[f32], position: f64, source_step: f64) -> f64 {
    // 0.44 reserves a transition band below rendered Nyquist so frequencies
    // that would fold back into the audible band are attenuated in time.
    let speed = source_step.abs().max(1.0);
    let cutoff = (RENDERED_CUTOFF / speed).min(RENDERED_CUTOFF);
    // Keep a constant number of sinc lobes in the rendered/output domain. A
    // fixed source-domain radius collapses to only 1.5 lobes at 8x and causes
    // both audible passband droop and near-Nyquist alias leakage.
    let radius =
        (SINC_RADIUS_OUTPUT_FRAMES * speed).clamp(MIN_SINC_RADIUS as f64, MAX_SINC_RADIUS as f64);
    let tap_radius = radius.ceil() as isize;
    let center = position.floor() as isize;
    let mut first_tap = center - tap_radius + 1;
    let mut last_tap = center + tap_radius;
    // Trim taps outside `|position - tap| < radius` once before the loop so
    // the inner convolution loop has no radial guard branch.
    while first_tap <= last_tap && (position - first_tap as f64) >= radius {
        first_tap += 1;
    }
    while last_tap >= first_tap && (last_tap as f64 - position) >= radius {
        last_tap -= 1;
    }
    if first_tap > last_tap {
        return cubic(channel, position);
    }

    let mut distance = position - first_tap as f64;
    let kernel_step = std::f64::consts::TAU * cutoff;
    let (kernel_step_sin, kernel_step_cos) = kernel_step.sin_cos();
    let (mut kernel_sin, mut kernel_cos) = (kernel_step * distance).sin_cos();
    let window_step = std::f64::consts::PI / radius;
    let (window_step_sin, window_step_cos) = window_step.sin_cos();
    let (mut window_sin, mut window_cos) = (window_step * distance).sin_cos();
    let mut weighted = 0.0;
    let mut weight_sum = 0.0;
    let two_cutoff = 2.0 * cutoff;
    const INV_PI: f64 = std::f64::consts::FRAC_1_PI;

    if first_tap >= 0 && (last_tap as usize) < channel.len() {
        // Interior fast path: slice bounds are checked once outside the loop.
        for &raw in &channel[first_tap as usize..=last_tap as usize] {
            let double_window_cos = 2.0 * window_cos * window_cos - 1.0;
            let window = 0.42 + 0.5 * window_cos + 0.08 * double_window_cos;
            let lowpass = if distance.abs() < 1e-9 {
                two_cutoff
            } else {
                kernel_sin * INV_PI / distance
            };
            let weight = lowpass * window;
            weighted += f64::from(raw) * weight;
            weight_sum += weight;

            let next_kernel_sin = kernel_sin * kernel_step_cos - kernel_cos * kernel_step_sin;
            let next_kernel_cos = kernel_cos * kernel_step_cos + kernel_sin * kernel_step_sin;
            kernel_sin = next_kernel_sin;
            kernel_cos = next_kernel_cos;
            let next_window_sin = window_sin * window_step_cos - window_cos * window_step_sin;
            let next_window_cos = window_cos * window_step_cos + window_sin * window_step_sin;
            window_sin = next_window_sin;
            window_cos = next_window_cos;
            distance -= 1.0;
        }
    } else {
        for tap in first_tap..=last_tap {
            let double_window_cos = 2.0 * window_cos * window_cos - 1.0;
            let window = 0.42 + 0.5 * window_cos + 0.08 * double_window_cos;
            let lowpass = if distance.abs() < 1e-9 {
                two_cutoff
            } else {
                kernel_sin * INV_PI / distance
            };
            let weight = lowpass * window;
            weighted += clamped_sample(channel, tap) * weight;
            weight_sum += weight;

            let next_kernel_sin = kernel_sin * kernel_step_cos - kernel_cos * kernel_step_sin;
            let next_kernel_cos = kernel_cos * kernel_step_cos + kernel_sin * kernel_step_sin;
            kernel_sin = next_kernel_sin;
            kernel_cos = next_kernel_cos;
            let next_window_sin = window_sin * window_step_cos - window_cos * window_step_sin;
            let next_window_cos = window_cos * window_step_cos + window_sin * window_step_sin;
            window_sin = next_window_sin;
            window_cos = next_window_cos;
            distance -= 1.0;
        }
    }

    if weight_sum.abs() > 1e-12 {
        weighted / weight_sum
    } else {
        cubic(channel, position)
    }
}

fn bandlimited_pair(left: &[f32], right: &[f32], position: f64, source_step: f64) -> (f64, f64) {
    let speed = source_step.abs().max(1.0);
    let cutoff = (RENDERED_CUTOFF / speed).min(RENDERED_CUTOFF);
    let radius =
        (SINC_RADIUS_OUTPUT_FRAMES * speed).clamp(MIN_SINC_RADIUS as f64, MAX_SINC_RADIUS as f64);
    let tap_radius = radius.ceil() as isize;
    let center = position.floor() as isize;
    let mut first_tap = center - tap_radius + 1;
    let mut last_tap = center + tap_radius;
    while first_tap <= last_tap && (position - first_tap as f64) >= radius {
        first_tap += 1;
    }
    while last_tap >= first_tap && (last_tap as f64 - position) >= radius {
        last_tap -= 1;
    }
    if first_tap > last_tap {
        return (cubic(left, position), cubic(right, position));
    }

    let mut distance = position - first_tap as f64;
    let kernel_step = std::f64::consts::TAU * cutoff;
    let (kernel_step_sin, kernel_step_cos) = kernel_step.sin_cos();
    let (mut kernel_sin, mut kernel_cos) = (kernel_step * distance).sin_cos();
    let window_step = std::f64::consts::PI / radius;
    let (window_step_sin, window_step_cos) = window_step.sin_cos();
    let (mut window_sin, mut window_cos) = (window_step * distance).sin_cos();
    let mut weighted_l = 0.0;
    let mut weighted_r = 0.0;
    let mut weight_sum = 0.0;
    let two_cutoff = 2.0 * cutoff;
    const INV_PI: f64 = std::f64::consts::FRAC_1_PI;
    let shared_len = left.len().min(right.len());

    if first_tap >= 0 && (last_tap as usize) < shared_len {
        let start = first_tap as usize;
        let end = last_tap as usize;
        for (&raw_l, &raw_r) in left[start..=end].iter().zip(&right[start..=end]) {
            let double_window_cos = 2.0 * window_cos * window_cos - 1.0;
            let window = 0.42 + 0.5 * window_cos + 0.08 * double_window_cos;
            let lowpass = if distance.abs() < 1e-9 {
                two_cutoff
            } else {
                kernel_sin * INV_PI / distance
            };
            let weight = lowpass * window;
            weighted_l += f64::from(raw_l) * weight;
            weighted_r += f64::from(raw_r) * weight;
            weight_sum += weight;

            let next_kernel_sin = kernel_sin * kernel_step_cos - kernel_cos * kernel_step_sin;
            let next_kernel_cos = kernel_cos * kernel_step_cos + kernel_sin * kernel_step_sin;
            kernel_sin = next_kernel_sin;
            kernel_cos = next_kernel_cos;
            let next_window_sin = window_sin * window_step_cos - window_cos * window_step_sin;
            let next_window_cos = window_cos * window_step_cos + window_sin * window_step_sin;
            window_sin = next_window_sin;
            window_cos = next_window_cos;
            distance -= 1.0;
        }
    } else {
        for tap in first_tap..=last_tap {
            let double_window_cos = 2.0 * window_cos * window_cos - 1.0;
            let window = 0.42 + 0.5 * window_cos + 0.08 * double_window_cos;
            let lowpass = if distance.abs() < 1e-9 {
                two_cutoff
            } else {
                kernel_sin * INV_PI / distance
            };
            let weight = lowpass * window;
            weighted_l += clamped_sample(left, tap) * weight;
            weighted_r += clamped_sample(right, tap) * weight;
            weight_sum += weight;

            let next_kernel_sin = kernel_sin * kernel_step_cos - kernel_cos * kernel_step_sin;
            let next_kernel_cos = kernel_cos * kernel_step_cos + kernel_sin * kernel_step_sin;
            kernel_sin = next_kernel_sin;
            kernel_cos = next_kernel_cos;
            let next_window_sin = window_sin * window_step_cos - window_cos * window_step_sin;
            let next_window_cos = window_cos * window_step_cos + window_sin * window_step_sin;
            window_sin = next_window_sin;
            window_cos = next_window_cos;
            distance -= 1.0;
        }
    }

    if weight_sum.abs() > 1e-12 {
        let inv_sum = 1.0 / weight_sum;
        (weighted_l * inv_sum, weighted_r * inv_sum)
    } else {
        (cubic(left, position), cubic(right, position))
    }
}

#[inline]
pub(crate) fn adaptive_sample_pair(
    left: &[f32],
    right: &[f32],
    position: f64,
    source_step: f64,
) -> Option<(f64, f64)> {
    let shared_len = left.len().min(right.len());
    if shared_len < 2 || !position.is_finite() || !source_step.is_finite() {
        return None;
    }
    if position < 0.0 || position >= shared_len.saturating_sub(1) as f64 {
        return None;
    }
    let speed = source_step.abs();
    if speed >= BANDLIMIT_BLEND_END {
        return Some(bandlimited_pair(left, right, position, speed));
    }
    let cubic_l = cubic(left, position);
    let cubic_r = cubic(right, position);
    if speed <= BANDLIMIT_BLEND_START {
        return Some((cubic_l, cubic_r));
    }
    let (sinc_l, sinc_r) = bandlimited_pair(left, right, position, speed);
    let blend = (speed - BANDLIMIT_BLEND_START) / (BANDLIMIT_BLEND_END - BANDLIMIT_BLEND_START);
    Some((
        cubic_l + (sinc_l - cubic_l) * blend,
        cubic_r + (sinc_r - cubic_r) * blend,
    ))
}

#[inline]
pub(crate) fn adaptive_sample_pair_with_derivatives(
    left: &[f32],
    right: &[f32],
    position: f64,
    source_step: f64,
) -> Option<[(f64, f64, f64); 2]> {
    let shared_len = left.len().min(right.len());
    if shared_len < 2 || !position.is_finite() || !source_step.is_finite() {
        return None;
    }
    if position < 0.0 || position >= shared_len.saturating_sub(1) as f64 {
        return None;
    }
    let index = position.floor() as isize;
    let t = position - index as f64;

    let (lp0, lp1, lp2, lp3) = four_neighbors(left, index);
    let la = lp2 - lp0;
    let lb = 2.0 * lp0 - 5.0 * lp1 + 4.0 * lp2 - lp3;
    let lc = 3.0 * (lp1 - lp2) + lp3 - lp0;
    let l_slope = 0.5 * (la + 2.0 * lb * t + 3.0 * lc * t * t);
    let l_curv = (lp0 - 2.0 * lp1 + lp2) * (1.0 - t) + (lp1 - 2.0 * lp2 + lp3) * t;

    let (rp0, rp1, rp2, rp3) = four_neighbors(right, index);
    let ra = rp2 - rp0;
    let rb = 2.0 * rp0 - 5.0 * rp1 + 4.0 * rp2 - rp3;
    let rc = 3.0 * (rp1 - rp2) + rp3 - rp0;
    let r_slope = 0.5 * (ra + 2.0 * rb * t + 3.0 * rc * t * t);
    let r_curv = (rp0 - 2.0 * rp1 + rp2) * (1.0 - t) + (rp1 - 2.0 * rp2 + rp3) * t;

    let speed = source_step.abs();
    if speed >= BANDLIMIT_BLEND_END {
        let (sinc_l, sinc_r) = bandlimited_pair(left, right, position, speed);
        return Some([(sinc_l, l_slope, l_curv), (sinc_r, r_slope, r_curv)]);
    }
    let cubic_l = lp1 + 0.5 * t * (la + t * (lb + t * lc));
    let cubic_r = rp1 + 0.5 * t * (ra + t * (rb + t * rc));
    if speed <= BANDLIMIT_BLEND_START {
        return Some([(cubic_l, l_slope, l_curv), (cubic_r, r_slope, r_curv)]);
    }
    let (sinc_l, sinc_r) = bandlimited_pair(left, right, position, speed);
    let blend = (speed - BANDLIMIT_BLEND_START) / (BANDLIMIT_BLEND_END - BANDLIMIT_BLEND_START);
    Some([
        (cubic_l + (sinc_l - cubic_l) * blend, l_slope, l_curv),
        (cubic_r + (sinc_r - cubic_r) * blend, r_slope, r_curv),
    ])
}

#[inline]
pub(crate) fn adaptive_sample(channel: &[f32], position: f64, source_step: f64) -> Option<f64> {
    if channel.len() < 2 || !position.is_finite() || !source_step.is_finite() {
        return None;
    }
    if position < 0.0 || position >= channel.len().saturating_sub(1) as f64 {
        return None;
    }

    let speed = source_step.abs();
    if speed >= BANDLIMIT_BLEND_END {
        return Some(bandlimited(channel, position, speed));
    }
    let cubic_sample = cubic(channel, position);
    if speed <= BANDLIMIT_BLEND_START {
        return Some(cubic_sample);
    }
    let sinc_sample = bandlimited(channel, position, speed);
    let blend = (speed - BANDLIMIT_BLEND_START) / (BANDLIMIT_BLEND_END - BANDLIMIT_BLEND_START);
    Some(cubic_sample + (sinc_sample - cubic_sample) * blend)
}

/// Evaluates the interpolated sample together with the local groove slope and
/// curvature from one 4-sample read and at most one bandlimited evaluation.
#[inline]
pub(crate) fn adaptive_sample_with_derivatives(
    channel: &[f32],
    position: f64,
    source_step: f64,
) -> Option<(f64, f64, f64)> {
    if channel.len() < 2 || !position.is_finite() || !source_step.is_finite() {
        return None;
    }
    if position < 0.0 || position >= channel.len().saturating_sub(1) as f64 {
        return None;
    }

    let index = position.floor() as isize;
    let t = position - index as f64;
    let (p0, p1, p2, p3) = four_neighbors(channel, index);
    let a = p2 - p0;
    let b = 2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3;
    let c = 3.0 * (p1 - p2) + p3 - p0;
    let slope = 0.5 * (a + 2.0 * b * t + 3.0 * c * t * t);
    let curvature = (p0 - 2.0 * p1 + p2) * (1.0 - t) + (p1 - 2.0 * p2 + p3) * t;

    let speed = source_step.abs();
    if speed >= BANDLIMIT_BLEND_END {
        return Some((bandlimited(channel, position, speed), slope, curvature));
    }
    let cubic_sample = p1 + 0.5 * t * (a + t * (b + t * c));
    if speed <= BANDLIMIT_BLEND_START {
        return Some((cubic_sample, slope, curvature));
    }
    let sinc_sample = bandlimited(channel, position, speed);
    let blend = (speed - BANDLIMIT_BLEND_START) / (BANDLIMIT_BLEND_END - BANDLIMIT_BLEND_START);
    Some((
        cubic_sample + (sinc_sample - cubic_sample) * blend,
        slope,
        curvature,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vocal_like_sample(position: f64) -> f64 {
        [
            (110.0, 0.38),
            (220.0, 0.24),
            (770.0, 0.18),
            (1_200.0, 0.12),
            (2_400.0, 0.08),
        ]
        .into_iter()
        .map(|(frequency, gain)| {
            gain * (std::f64::consts::TAU * frequency * position / 48_000.0).sin()
        })
        .sum()
    }

    fn sine(frames: usize, cycles_per_frame: f64) -> Vec<f32> {
        (0..frames)
            .map(|frame| (std::f64::consts::TAU * cycles_per_frame * frame as f64).sin() as f32)
            .collect()
    }

    fn rendered_rms(channel: &[f32], source_step: f64) -> f64 {
        let mut position = if source_step >= 0.0 {
            64.25
        } else {
            channel.len() as f64 - 64.25
        };
        let mut sum = 0.0;
        let mut count = 0;
        while position >= 64.0 && position < channel.len() as f64 - 64.0 {
            let sample = adaptive_sample(channel, position, source_step).unwrap();
            sum += sample * sample;
            count += 1;
            position += source_step;
        }
        (sum / count as f64).sqrt()
    }

    fn bandlimited_reference(channel: &[f32], position: f64, source_step: f64) -> f64 {
        let speed = source_step.abs().max(1.0);
        let cutoff = (RENDERED_CUTOFF / speed).min(RENDERED_CUTOFF);
        let radius = (SINC_RADIUS_OUTPUT_FRAMES * speed)
            .clamp(MIN_SINC_RADIUS as f64, MAX_SINC_RADIUS as f64);
        let tap_radius = radius.ceil() as isize;
        let center = position.floor() as isize;
        let mut weighted = 0.0;
        let mut weight_sum = 0.0;
        for tap in (center - tap_radius + 1)..=(center + tap_radius) {
            let distance = position - tap as f64;
            let normalized_distance = (distance / radius).abs();
            if normalized_distance >= 1.0 {
                continue;
            }
            let window = 0.42
                + 0.5 * (std::f64::consts::PI * normalized_distance).cos()
                + 0.08 * (std::f64::consts::TAU * normalized_distance).cos();
            let weight = 2.0 * cutoff * sinc(2.0 * cutoff * distance) * window;
            weighted += clamped_sample(channel, tap) * weight;
            weight_sum += weight;
        }
        weighted / weight_sum
    }

    #[test]
    fn normal_speed_retains_the_low_latency_cubic_path() {
        let channel = sine(512, 0.08);
        let position = 127.375;
        assert!(
            (adaptive_sample(&channel, position, 1.0).unwrap() - cubic(&channel, position)).abs()
                < 1e-12
        );
    }

    #[test]
    fn recurrence_kernel_matches_the_direct_sinc_reference() {
        let channel = (0..4_096)
            .map(|frame| {
                let first = (std::f64::consts::TAU * 0.031 * frame as f64).sin();
                let second = (std::f64::consts::TAU * 0.173 * frame as f64).sin();
                (first * 0.73 + second * 0.27) as f32
            })
            .collect::<Vec<_>>();
        for source_step in [1.5, 2.0, 4.0, 8.0, 10.0] {
            for position in [512.125, 1_024.5, 2_047.875] {
                let optimized = bandlimited(&channel, position, source_step);
                let reference = bandlimited_reference(&channel, position, source_step);
                assert!(
                    (optimized - reference).abs() < 1e-11,
                    "{source_step}x at {position}: {optimized} != {reference}"
                );
            }
        }
    }

    #[test]
    fn adaptive_filter_changes_continuously_across_blend_and_support_boundaries() {
        let channel = (0..4_096)
            .map(|frame| {
                let first = (std::f64::consts::TAU * 0.043 * frame as f64).sin();
                let second = (std::f64::consts::TAU * 0.211 * frame as f64).sin();
                (first * 0.61 + second * 0.39) as f32
            })
            .collect::<Vec<_>>();
        let epsilon = 1e-7;
        let boundaries = [BANDLIMIT_BLEND_START, BANDLIMIT_BLEND_END]
            .into_iter()
            .chain((13..=80).map(|radius| radius as f64 / SINC_RADIUS_OUTPUT_FRAMES));
        for source_step in boundaries {
            let before = adaptive_sample(&channel, 2_047.375, source_step - epsilon).unwrap();
            let after = adaptive_sample(&channel, 2_047.375, source_step + epsilon).unwrap();
            assert!(
                (after - before).abs() < 1e-6,
                "filter jumped from {before} to {after} around {source_step}x"
            );
        }
    }

    #[test]
    fn high_speed_filter_rejects_a_stopband_sweep_in_both_directions() {
        for source_step in [2.0_f64, 4.0, 8.0, -2.0, -4.0, -8.0] {
            for cycles_per_output_frame in [0.58, 0.72, 0.88] {
                let cycles_per_source_frame = cycles_per_output_frame / source_step.abs();
                let above_rendered_nyquist = sine(16_384, cycles_per_source_frame);
                let rms = rendered_rms(&above_rendered_nyquist, source_step);
                assert!(
                    rms < 0.003,
                    "{source_step}x at {cycles_per_output_frame} cycles/output-frame \
                     leaked {rms} RMS"
                );
            }
        }
    }

    #[test]
    fn high_speed_filter_preserves_a_passband_sweep_in_both_directions() {
        for source_step in [2.0_f64, 4.0, 8.0, -2.0, -4.0, -8.0] {
            for cycles_per_output_frame in [0.04, 0.12, 0.24, 0.32] {
                let cycles_per_source_frame = cycles_per_output_frame / source_step.abs();
                let passband = sine(16_384, cycles_per_source_frame);
                let rms = rendered_rms(&passband, source_step);
                assert!(
                    (rms - std::f64::consts::FRAC_1_SQRT_2).abs() < 0.012,
                    "{source_step}x at {cycles_per_output_frame} cycles/output-frame \
                     produced {rms} RMS"
                );
            }
        }
    }

    #[test]
    fn interpolation_is_direction_symmetric_at_every_high_speed_tier() {
        let channel = sine(2_048, 0.07);
        for source_step in [2.0, 4.0, 8.0] {
            for position in [128.125, 511.5, 1_024.875] {
                let forward = adaptive_sample(&channel, position, source_step).unwrap();
                let reverse = adaptive_sample(&channel, position, -source_step).unwrap();
                assert!((forward - reverse).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn vocal_like_waveform_is_only_time_scaled_at_odd_signed_speeds() {
        let channel = (0..65_536)
            .map(|frame| vocal_like_sample(frame as f64) as f32)
            .collect::<Vec<_>>();
        for source_step in [
            0.125_f64, 0.37, 0.70, 1.0, 1.35, 2.0, -0.125, -0.37, -0.70, -1.35, -2.0,
        ] {
            let mut position = if source_step > 0.0 {
                8_192.375
            } else {
                57_343.625
            };
            let mut error_energy = 0.0;
            let mut reference_energy = 0.0;
            for _ in 0..8_192 {
                let rendered = adaptive_sample(&channel, position, source_step).unwrap();
                let reference = vocal_like_sample(position);
                error_energy += (rendered - reference).powi(2);
                reference_energy += reference.powi(2);
                position += source_step;
            }
            let normalized_error = (error_energy / reference_energy).sqrt();
            assert!(
                normalized_error < 0.006,
                "{source_step}x vocal time scaling had {normalized_error} normalized RMS error",
            );
        }
    }

    #[test]
    fn accelerating_hand_path_preserves_vocal_waveform_phase() {
        let channel = (0..65_536)
            .map(|frame| vocal_like_sample(frame as f64) as f32)
            .collect::<Vec<_>>();
        let mut position = 24_000.375;
        let mut error_energy = 0.0;
        let mut reference_energy = 0.0;
        for frame in 0..12_000 {
            let progress = frame as f64 / 11_999.0;
            let source_step = -0.8 + 2.4 * progress;
            let rendered = adaptive_sample(&channel, position, source_step).unwrap();
            let reference = vocal_like_sample(position);
            error_energy += (rendered - reference).powi(2);
            reference_energy += reference.powi(2);
            position += source_step;
        }
        let normalized_error = (error_energy / reference_energy).sqrt();
        assert!(
            normalized_error < 0.006,
            "accelerating vocal path had {normalized_error} normalized RMS error",
        );
    }

    #[test]
    fn stereo_pair_resampler_matches_single_channel_kernel() {
        let left = sine(4_096, 0.067);
        let right = sine(4_096, 0.141);
        for step in [0.4, 1.0, 1.25, 2.5, 6.0, -4.0] {
            for pos in [128.375, 1_024.625, 3_000.125] {
                let (pl, pr) = adaptive_sample_pair(&left, &right, pos, step).unwrap();
                let sl = adaptive_sample(&left, pos, step).unwrap();
                let sr = adaptive_sample(&right, pos, step).unwrap();
                assert!((pl - sl).abs() < 1e-12);
                assert!((pr - sr).abs() < 1e-12);
            }
        }
    }
}
