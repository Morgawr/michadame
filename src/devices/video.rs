use crate::video::types::{Resolution, VideoFormat};
use anyhow::{Context, Result};
use std::collections::HashMap;
use v4l::frameinterval::{FrameIntervalEnum, Stepwise as FrameIntervalStepwise};
use v4l::framesize::FrameSizeEnum;
use v4l::video::Capture;

const STANDARD_FRAMERATES: [u32; 6] = [60, 50, 30, 25, 24, 15];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameDimensions {
    width: u32,
    height: u32,
}

pub fn find_video_devices() -> Result<Vec<String>> {
    let mut devices: Vec<String> = v4l::context::enum_devices()
        .into_iter()
        .filter_map(|node| node.path().to_str().map(str::to_string))
        .collect();
    devices.sort();
    Ok(devices)
}

fn extract_dimensions(size: &FrameSizeEnum) -> Option<FrameDimensions> {
    let (width, height) = match size {
        FrameSizeEnum::Discrete(res) => (res.width, res.height),
        FrameSizeEnum::Stepwise(res) => (res.max_width, res.max_height),
    };
    (width > 0 && height > 0).then_some(FrameDimensions { width, height })
}

fn fps_from_fraction(frac: &v4l::Fraction) -> Option<u32> {
    (frac.numerator > 0).then(|| (frac.denominator as f64 / frac.numerator as f64).round() as u32)
}

fn push_unique_fps(framerates: &mut Vec<u32>, fps: u32) {
    if !framerates.contains(&fps) {
        framerates.push(fps);
    }
}

fn append_stepwise_framerates(stepwise: &FrameIntervalStepwise, framerates: &mut Vec<u32>) {
    let Some(max_fps) = fps_from_fraction(&stepwise.min) else {
        return;
    };
    let min_fps = fps_from_fraction(&stepwise.max).unwrap_or(max_fps);
    if max_fps > 0 {
        push_unique_fps(framerates, max_fps);
    }
    for &std_fps in &STANDARD_FRAMERATES {
        if (min_fps..=max_fps).contains(&std_fps) {
            push_unique_fps(framerates, std_fps);
        }
    }
}

fn collect_interval_framerates(interval: &FrameIntervalEnum, framerates: &mut Vec<u32>) {
    match interval {
        FrameIntervalEnum::Discrete(frac) => {
            if let Some(fps) = fps_from_fraction(frac) {
                push_unique_fps(framerates, fps);
            }
        }
        FrameIntervalEnum::Stepwise(stepwise) => {
            append_stepwise_framerates(stepwise, framerates);
        }
    }
}

fn query_framerates(dev: &v4l::Device, fourcc: v4l::FourCC, dims: FrameDimensions) -> Vec<u32> {
    let mut framerates = Vec::new();
    if let Ok(intervals) = dev.enum_frameintervals(fourcc, dims.width, dims.height) {
        for ival in intervals {
            collect_interval_framerates(&ival.interval, &mut framerates);
        }
    }
    framerates.sort_unstable_by(|a, b| b.cmp(a));
    framerates
}

fn populate_format_resolutions(dev: &v4l::Device, fourcc: v4l::FourCC, entry: &mut VideoFormat) {
    if let Ok(sizes) = dev.enum_framesizes(fourcc) {
        for dims in sizes.iter().filter_map(|sz| extract_dimensions(&sz.size)) {
            let already_seen = entry
                .resolutions
                .iter()
                .any(|r| r.width == dims.width && r.height == dims.height);
            if !already_seen {
                let framerates = query_framerates(dev, fourcc, dims);
                entry.resolutions.push(Resolution {
                    width: dims.width,
                    height: dims.height,
                    framerates,
                });
            }
        }
    }
    entry
        .resolutions
        .sort_unstable_by(|a, b| b.width.cmp(&a.width).then_with(|| b.height.cmp(&a.height)));
}

pub fn find_video_formats(device_path: &str) -> Result<Vec<VideoFormat>> {
    let dev = v4l::Device::with_path(device_path).context("Failed to open video device")?;
    let formats_info = dev.enum_formats().unwrap_or_default();
    let mut formats_map = HashMap::new();

    for fmt in formats_info {
        let fourcc = std::str::from_utf8(&fmt.fourcc.repr)
            .unwrap_or("UNKN")
            .to_string();
        let entry = formats_map
            .entry(fourcc.clone())
            .or_insert_with(|| VideoFormat {
                fourcc,
                description: fmt.description.clone(),
                resolutions: Vec::new(),
            });
        populate_format_resolutions(&dev, fmt.fourcc, entry);
    }

    let mut result: Vec<VideoFormat> = formats_map.into_values().collect();
    result.sort_by(|a, b| a.description.cmp(&b.description));
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fps_from_fraction_and_stepwise_collection() {
        assert_eq!(fps_from_fraction(&v4l::Fraction::new(0, 60)), None);
        assert_eq!(fps_from_fraction(&v4l::Fraction::new(1, 60)), Some(60));
        assert_eq!(
            fps_from_fraction(&v4l::Fraction::new(1001, 60000)),
            Some(60)
        );

        let stepwise = FrameIntervalStepwise {
            min: v4l::Fraction::new(1, 60),
            max: v4l::Fraction::new(1, 24),
            step: v4l::Fraction::new(1, 1),
        };
        let mut framerates = Vec::new();
        collect_interval_framerates(&FrameIntervalEnum::Stepwise(stepwise), &mut framerates);
        assert_eq!(framerates, vec![60, 50, 30, 25, 24]);
    }
}
