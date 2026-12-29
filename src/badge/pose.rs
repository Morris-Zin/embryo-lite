//! YuNet, with the MIT licence beside the model. Only the two small, unmirrored
//! JPEGs are processed here. Do not accept landmarks or a verdict from a client.
use std::io::Cursor;
use std::sync::LazyLock;

use image::{ImageDecoder, codecs::jpeg::JpegDecoder};
use rten::Model;
use rten_tensor::{NdTensor, prelude::*};

static MODEL: LazyLock<Option<Model>> =
    LazyLock::new(|| Model::load_static_slice(include_bytes!("yunet.onnx")).ok());

#[derive(Clone, Copy)]
struct Face {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    yaw: f32,
    score: f32,
}

impl Face {
    fn near(self, other: Face) -> bool {
        (self.x - other.x).abs() < self.width.max(other.width) * 0.5
            && (self.y - other.y).abs() < self.height.max(other.height) * 0.5
    }

    fn turned(self, other: Face, left: bool) -> bool {
        let direction = if left { 1.0 } else { -1.0 };
        self.near(other)
            && (0.65..=1.5).contains(&(other.height / self.height))
            && self.yaw.abs() <= 0.14
            && direction * other.yaw >= 0.13
            && direction * (other.yaw - self.yaw) >= 0.16
    }
}

pub(super) fn matches(front: &str, turned: &str, left: bool) -> bool {
    if front == turned {
        return false;
    }
    face(front).is_some_and(|first| face(turned).is_some_and(|last| first.turned(last, left)))
}

fn face(encoded: &str) -> Option<Face> {
    let bytes = hex::decode(encoded).ok()?;
    let decoder = JpegDecoder::new(Cursor::new(bytes)).ok()?;
    if decoder.dimensions() != (320, 240) {
        return None;
    }
    let pixels = image::DynamicImage::from_decoder(decoder).ok()?.into_rgb8();
    let mut input = NdTensor::<f32, 4>::zeros([1, 3, 256, 320]);
    for (x, y, rgb) in pixels.enumerate_pixels() {
        for channel in 0..3 {
            input[[0, channel, y as usize, x as usize]] = f32::from(rgb[2 - channel]);
        }
    }
    let net = MODEL.as_ref()?;
    let mut outputs = Vec::new();
    for stride in [8, 16, 32] {
        for name in ["cls", "obj", "bbox", "kps"] {
            outputs.push(net.node_id(&format!("{name}_{stride}")).ok()?);
        }
    }
    let parts = net
        .run(
            vec![(*net.input_ids().first()?, input.view().into())],
            &outputs,
            None,
        )
        .ok()?;
    let tensors: Vec<NdTensor<f32, 3>> = parts
        .into_iter()
        .map(TryInto::try_into)
        .collect::<Result<_, _>>()
        .ok()?;
    let mut faces = Vec::new();
    for (level, stride) in tensors.chunks_exact(4).zip([8, 16, 32]) {
        let [cls, obj, bbox, kps] = level else {
            return None;
        };
        let step = stride as f32;
        for i in 0..(320 / stride) * (256 / stride) {
            let score = (cls[[0, i, 0]] * obj[[0, i, 0]]).sqrt();
            if score < 0.75 {
                continue;
            }
            let width = bbox[[0, i, 2]].exp() * step;
            let height = bbox[[0, i, 3]].exp() * step;
            let x = (bbox[[0, i, 0]] + (i % (320 / stride)) as f32) * step;
            let y = (bbox[[0, i, 1]] + (i / (320 / stride)) as f32) * step;
            // Project the nose onto the perpendicular to the eyes-to-mouth axis.
            // This cancels tilting the whole picture and changes of scale.
            let k = |n: usize| kps[[0, i, n]];
            let dx = (k(6) + k(8) - k(0) - k(2)) * 0.5;
            let dy = (k(7) + k(9) - k(1) - k(3)) * 0.5;
            let nx = k(4) - (k(0) + k(2)) * 0.5;
            let ny = k(5) - (k(1) + k(3)) * 0.5;
            let yaw = (nx * dy - ny * dx) / (dx * dx + dy * dy);
            faces.push(Face {
                x,
                y,
                width,
                height,
                yaw,
                score,
            });
        }
    }
    let best = *faces.iter().max_by(|a, b| a.score.total_cmp(&b.score))?;
    // Adjacent cells often describe the same face.
    if faces.iter().any(|f| !best.near(*f))
        || best.height < 60.0
        || best.x - best.width / 2.0 < -6.4
        || best.x + best.width / 2.0 > 326.4
        || best.y - best.height / 2.0 < -4.8
        || best.y + best.height / 2.0 > 244.8
    {
        return None;
    }
    Some(best)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_requested_change_of_pose_counts() {
        let first = Face {
            x: 160.,
            y: 120.,
            width: 100.,
            height: 120.,
            yaw: 0.,
            score: 0.95,
        };
        let turn = Face { yaw: 0.25, ..first };
        assert!(first.turned(turn, true));
        assert!(first.turned(
            Face {
                yaw: -0.25,
                ..first
            },
            false
        ));
        assert!(!first.turned(turn, false));
        assert!(!first.turned(first, true));
        assert!(!first.turned(Face { x: 260., ..turn }, true));
        assert!(!turn.turned(first, false));
    }

    #[test]
    fn an_empty_room_or_bad_file_cannot_sign_in() {
        assert!(MODEL.is_some());
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut bytes)
            .encode_image(&image::RgbImage::new(320, 240))
            .unwrap();
        assert!(face(&hex::encode(bytes)).is_none());
        assert!(!matches("00", "invalid", true));
    }
}
