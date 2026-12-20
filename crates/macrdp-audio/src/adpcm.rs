//! Microsoft ADPCM (WAVE_FORMAT_ADPCM), stereo, four bits per sample.
use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};

const PREDICTORS: [(i16, i16); 7] = [
    (256, 0), (512, -256), (0, 0), (192, 64), (240, 0), (460, -208), (392, -232),
];

pub fn frames_per_block(bytes: u16) -> u16 {
    // The 14-byte stereo header contains two frames. Each following byte holds one.
    2 + (bytes - 14)
}

pub fn stereo_48k(bytes: u16) -> AudioFormat {
    let frames = frames_per_block(bytes);
    let mut extra = Vec::with_capacity(32);
    extra.extend(frames.to_le_bytes());
    extra.extend((PREDICTORS.len() as u16).to_le_bytes());
    for (a, b) in PREDICTORS {
        extra.extend(a.to_le_bytes());
        extra.extend(b.to_le_bytes());
    }
    AudioFormat {
        format: WaveFormat::ADPCM,
        n_channels: 2,
        n_samples_per_sec: 48_000,
        n_avg_bytes_per_sec: 48_000 * u32::from(bytes) / u32::from(frames),
        n_block_align: bytes,
        bits_per_sample: 4,
        data: Some(extra),
    }
}

/// Encode one independently decodable block. No lookahead into the next packet.
pub fn encode_stereo(pcm: &[i16]) -> Vec<u8> {
    const SCALE: [i32; 9] = [230, 230, 230, 230, 307, 409, 512, 614, 768];
    let frames = pcm.len() / 2;
    let mut block = vec![0; frames + 12];
    for ch in 0..2 {
        // Choose a predictor per channel by the absolute residual over this block.
        let mut errors = [0u32; 7];
        for i in (4 + ch..pcm.len()).step_by(2) {
            let (x, y) = (i32::from(pcm[i - 2]), i32::from(pcm[i - 4]));
            for (err, (a, b)) in errors.iter_mut().zip(PREDICTORS) {
                let estimate = (x * i32::from(a) + y * i32::from(b)) / 256;
                *err += estimate.abs_diff(i32::from(pcm[i]));
            }
        }
        let (index, error) = errors.iter().enumerate().min_by_key(|(_, e)| *e).unwrap();
        let (a, b) = PREDICTORS[index];
        let mut delta = (*error as i32 / (frames as i32 - 2)).clamp(16, 32767);
        block[ch] = index as u8;
        let mut recent = i32::from(pcm[ch + 2]);
        let mut older = i32::from(pcm[ch]);
        for (offset, value) in [(2, delta), (6, recent), (10, older)] {
            let start = offset + ch * 2;
            block[start..start + 2].copy_from_slice(&(value as i16).to_le_bytes());
        }
        for (out, &sample) in block[14..].iter_mut().zip(pcm[4 + ch..].iter().step_by(2)) {
            let estimate = (i32::from(a) * recent + i32::from(b) * older) / 256;
            let diff = i32::from(sample) - estimate;
            let code = ((diff + diff.signum() * (delta / 2)) / delta).clamp(-8, 7);
            *out |= (code as u8 & 15) << (4 - 4 * ch);
            // Advance from the decoder's reconstruction to avoid accumulating error.
            older = recent;
            recent = (estimate + code * delta).clamp(-32768, 32767);
            delta = (delta * SCALE[code.unsigned_abs() as usize] / 256).max(16);
        }
    }
    block
}
