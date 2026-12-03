//! Preview thumbnails for seeking: Roku's BIF, which Plex clients read.

use std::fs::{self, File};
use std::io::{BufWriter, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::process::Command;

use crate::engine::{input, output_directory, produced, run, Picture, ScanError, Tools};
use crate::report::{FileRole, Produced};

const MAGIC: [u8; 8] = [0x89, 0x42, 0x49, 0x46, 0x0D, 0x0A, 0x1A, 0x0A];
const HEADER_LENGTH: usize = 64;

/// The name the reference gives its one quality of index.
const NAME: &str = "index-sd.bif";

/// The pictures a BIF may hold: a picture every second over a week. Past it, the index is
/// not read; a file claiming more is not one this server made.
const MAX_PICTURES: u32 = 604_800;

/// The largest picture read back: ours are 320×240 JPEGs of a few kilobytes.
const MAX_PICTURE_BYTES: u64 = 1 << 20;

/// Which frames the pictures are drawn from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewFrames {
    /// The frame shown at every interval: every frame is decoded.
    Every,
    /// The first key frame of every interval, kept at its own time: only key frames are
    /// decoded, several times faster, and the pictures are as far apart as they are.
    KeyFrames,
}

/// Draws a picture about every `interval_s` seconds from `frames`, fitted inside 320×240 at
/// JPEG quality 3, and packs them into `out/index-sd.bif`, each at the time of its frame.
///
/// The reference decodes key frames only (`GenerateBIFKeyframesOnly`) but files each at the
/// next interval, showing the last key frame before a time as if it were the frame at it:
/// seconds early wherever key frames are far apart. Neither mode here does.
///
/// # Errors
///
/// [`ScanError::Unsupported`] when the file has no video, [`ScanError::Unreadable`] when ffmpeg
/// cannot decode it, [`ScanError::File`] when the frames cannot be read back or the index
/// written.
pub async fn preview_index(
    tools: &Tools,
    path: &Path,
    interval_s: u32,
    frames: PreviewFrames,
    out: &Path,
) -> Result<Produced, ScanError> {
    let picture = Picture::of(tools, path)
        .await?
        .ok_or_else(|| ScanError::Unsupported("the file has no video track".to_owned()))?;
    let directory = output_directory(out)?;
    let images = directory.join("bif-frames");
    fs::create_dir(&images).map_err(|source| ScanError::File {
        path: images.clone(),
        source,
    })?;
    let result = extract_and_pack(
        tools, path, &picture, interval_s, frames, &directory, &images,
    )
    .await;
    // The images are an intermediate; whatever happened, they do not stay behind.
    let _ = fs::remove_dir_all(&images);
    let count = result?;
    Ok(Produced {
        files: vec![produced(
            &directory,
            NAME.to_owned(),
            FileRole::PreviewIndex {
                frames: count,
                interval_ms: interval_s * 1000,
            },
        )?],
    })
}

async fn extract_and_pack(
    tools: &Tools,
    path: &Path,
    picture: &Picture,
    interval_s: u32,
    frames: PreviewFrames,
    directory: &Path,
    images: &Path,
) -> Result<u32, ScanError> {
    let (skip, select) = match frames {
        // `round=up` gives each interval the last frame shown at its start.
        PreviewFrames::Every => (
            "default",
            format!("fps=fps={:.6}:round=up", 1.0 / f64::from(interval_s)),
        ),
        PreviewFrames::KeyFrames => (
            "nokey",
            format!(
                "select='isnan(prev_selected_t)+gt(floor(t/{interval_s}),floor(prev_selected_t/{interval_s}))'"
            ),
        ),
    };
    let filter = format!(
        "[0:V:0] {select},scale=w=320:h=240:force_original_aspect_ratio=decrease{} [out]",
        picture.to_sdr()
    );
    run(
        "ffmpeg",
        Command::new(&tools.ffmpeg)
            .args(["-hide_banner", "-nostats", "-loglevel", "error"])
            .args(picture.decoder())
            .args(["-skip_frame:v", skip, "-i"])
            .arg(input(path))
            .args([
                "-threads",
                "0",
                "-q",
                "3",
                "-filter_complex",
                &filter,
                "-map",
                "[out]",
                // Each image is named after its time in milliseconds.
                "-fps_mode",
                "passthrough",
                "-enc_time_base",
                "1/1000",
                "-frame_pts",
                "1",
            ])
            .arg(input(&images.join("img-%d.jpg"))),
    )
    .await?;
    let read_error = |source| ScanError::File {
        path: images.to_owned(),
        source,
    };
    let mut timed = Vec::new();
    for entry in fs::read_dir(images).map_err(read_error)? {
        let image = entry.map_err(read_error)?.path();
        let time_ms = image
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("img-")?.strip_suffix(".jpg"))
            .and_then(|time| time.parse::<i64>().ok())
            .ok_or_else(|| malformed("an image not named after its time"))?;
        // A frame a little before the start, as when the sound starts first, is shown at it.
        timed.push((u32::try_from(time_ms.max(0)).unwrap_or(u32::MAX), image));
    }
    timed.sort();
    let target = directory.join(NAME);
    pack(&timed, &target).map_err(|source| ScanError::File {
        path: target,
        source,
    })
}

/// A BIF's index, read back: when each picture is shown and where it lies in the file.
///
/// Only what this server wrote is read, by the layout it writes it in, and every offset is
/// checked against the file's length before anything is read from it: a BIF is our own file,
/// not media, but it is still read as one that could have been tampered with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewIndex {
    /// Each picture's time in milliseconds, in order.
    times_ms: Vec<u64>,
    /// Where each picture starts, then where the last one ends.
    offsets: Vec<u64>,
}

impl PreviewIndex {
    /// Reads the index of the BIF at `path`.
    ///
    /// # Errors
    ///
    /// [`ScanError::File`] when it cannot be read, [`ScanError::Output`] when it is not a BIF
    /// as this server writes them.
    pub async fn read(path: &Path) -> Result<Self, ScanError> {
        let file_error = |source| ScanError::File {
            path: path.to_owned(),
            source,
        };
        let mut file = tokio::fs::File::open(path).await.map_err(file_error)?;
        let length = file.metadata().await.map_err(file_error)?.len();
        let mut header = [0; HEADER_LENGTH];
        file.read_exact(&mut header).await.map_err(file_error)?;
        let word = |bytes: &[u8], at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        if header[..8] != MAGIC {
            return Err(malformed("not a BIF"));
        }
        let count = word(&header, 12);
        if count == 0 || count > MAX_PICTURES {
            return Err(malformed(
                "no picture, or more than any BIF this server makes",
            ));
        }
        // The unit of the timestamps, in milliseconds; 0 is the format's one second.
        let unit = match word(&header, 16) {
            0 => 1000,
            unit => u64::from(unit),
        };
        let entries = count as usize + 1;
        let mut index = vec![0; entries * 8];
        file.seek(SeekFrom::Start(HEADER_LENGTH as u64))
            .await
            .map_err(file_error)?;
        file.read_exact(&mut index).await.map_err(file_error)?;
        let mut times_ms = Vec::with_capacity(count as usize);
        let mut offsets = Vec::with_capacity(entries);
        for entry in 0..entries {
            let offset = u64::from(word(&index, entry * 8 + 4));
            if offset > length || offsets.last().is_some_and(|previous| offset < *previous) {
                return Err(malformed("an offset past the file or out of order"));
            }
            offsets.push(offset);
            if entry < count as usize {
                times_ms.push(u64::from(word(&index, entry * 8)) * unit);
            }
        }
        Ok(Self { times_ms, offsets })
    }

    pub fn picture_count(&self) -> usize {
        self.times_ms.len()
    }

    /// The picture shown nearest `at_ms`; the last one past the end.
    pub fn nearest(&self, at_ms: u64) -> usize {
        let after = self.times_ms.partition_point(|time| *time <= at_ms);
        match after {
            0 => 0,
            after if after == self.times_ms.len() => after - 1,
            after => {
                let (before, next) = (self.times_ms[after - 1], self.times_ms[after]);
                if at_ms - before <= next - at_ms {
                    after - 1
                } else {
                    after
                }
            }
        }
    }

    /// The JPEG of picture `number`, read from the BIF at `path` this index was read from.
    ///
    /// # Errors
    ///
    /// [`ScanError::File`] when it cannot be read, [`ScanError::Output`] for a picture this
    /// index does not hold or one larger than any this server makes.
    pub async fn picture(&self, path: &Path, number: usize) -> Result<Vec<u8>, ScanError> {
        let (Some(start), Some(end)) = (self.offsets.get(number), self.offsets.get(number + 1))
        else {
            return Err(malformed("no such picture"));
        };
        let size = end - start;
        if size > MAX_PICTURE_BYTES {
            return Err(malformed("a picture larger than any this server makes"));
        }
        let file_error = |source| ScanError::File {
            path: path.to_owned(),
            source,
        };
        let mut file = tokio::fs::File::open(path).await.map_err(file_error)?;
        file.seek(SeekFrom::Start(*start))
            .await
            .map_err(file_error)?;
        // Bounded just above, so it fits in memory and in `usize`.
        let mut picture = vec![0; usize::try_from(size).unwrap_or(0)];
        file.read_exact(&mut picture).await.map_err(file_error)?;
        Ok(picture)
    }
}

fn malformed(message: &str) -> ScanError {
    ScanError::Output {
        tool: "bif",
        message: message.to_owned(),
    }
}

/// Writes the BIF: a 64-byte header, an index of `(timestamp, offset)` pairs closed by
/// `(0xFFFFFFFF, end)`, then the JPEGs back to back, from images in time order with their
/// times in milliseconds. Timestamps are in the header's unit: whole seconds when they all
/// are, which a separation of 0 means, as the reference writes it; milliseconds otherwise.
fn pack(images: &[(u32, PathBuf)], target: &Path) -> std::io::Result<u32> {
    let too_large =
        || std::io::Error::new(std::io::ErrorKind::InvalidData, "a BIF is limited to 4 GiB");
    let count = u32::try_from(images.len()).map_err(|_| too_large())?;
    let unit_ms: u32 = if images.iter().all(|(time_ms, _)| time_ms % 1000 == 0) {
        1000
    } else {
        1
    };
    let mut sizes = Vec::with_capacity(images.len());
    for (_, image) in images {
        sizes.push(fs::metadata(image)?.len());
    }
    let mut offset = (HEADER_LENGTH + (images.len() + 1) * 8) as u64;
    let mut index = Vec::with_capacity((images.len() + 1) * 8);
    for ((time_ms, _), size) in images.iter().zip(&sizes) {
        index.extend_from_slice(&(time_ms / unit_ms).to_le_bytes());
        index.extend_from_slice(
            &u32::try_from(offset)
                .map_err(|_| too_large())?
                .to_le_bytes(),
        );
        offset += size;
    }
    index.extend_from_slice(&u32::MAX.to_le_bytes());
    index.extend_from_slice(
        &u32::try_from(offset)
            .map_err(|_| too_large())?
            .to_le_bytes(),
    );

    // `create_new`: a file already there was put by someone else, and is not overwritten.
    let mut file = BufWriter::new(File::options().write(true).create_new(true).open(target)?);
    let mut header = [0; HEADER_LENGTH];
    header[..8].copy_from_slice(&MAGIC);
    header[12..16].copy_from_slice(&count.to_le_bytes());
    if unit_ms != 1000 {
        header[16..20].copy_from_slice(&unit_ms.to_le_bytes());
    }
    file.write_all(&header)?;
    file.write_all(&index)?;
    for (_, image) in images {
        file.write_all(&fs::read(image)?)?;
    }
    file.flush()?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn packs_the_reference_layout() {
        let directory =
            std::env::temp_dir().join(format!("klapz-scanner-bif-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let first = directory.join("img-000001.jpg");
        let second = directory.join("img-000002.jpg");
        fs::write(&first, [1, 2, 3]).unwrap();
        fs::write(&second, [4, 5]).unwrap();
        let target = directory.join(NAME);
        let _ = fs::remove_file(&target);

        assert_eq!(pack(&[(0, first), (2_000, second)], &target).unwrap(), 2);
        let bytes = fs::read(&target).unwrap();
        fs::remove_dir_all(&directory).unwrap();

        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        assert_eq!(&bytes[..8], &MAGIC);
        assert_eq!(word(8), 0, "version");
        assert_eq!(word(12), 2, "count");
        assert_eq!(word(16), 0, "separation, meaning one second");
        let data = 64 + 3 * 8;
        let start = u32::try_from(data).unwrap();
        assert_eq!((word(64), word(68)), (0, start));
        assert_eq!((word(72), word(76)), (2, start + 3));
        assert_eq!((word(80), word(84)), (u32::MAX, start + 5));
        assert_eq!(&bytes[data..], &[1, 2, 3, 4, 5]);
    }

    #[tokio::test]
    async fn key_frames_keep_their_own_times_to_the_millisecond() {
        let directory =
            std::env::temp_dir().join(format!("klapz-scanner-bif-keys-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        // Key frames of a web release, far apart in places: 0 s, 1.64 s, 9.16 s.
        let images: Vec<(u32, PathBuf)> = [0, 1_640, 9_160]
            .into_iter()
            .zip(0_u8..)
            .map(|(time_ms, number)| {
                let image = directory.join(format!("img-{time_ms}.jpg"));
                fs::write(&image, [number]).unwrap();
                (time_ms, image)
            })
            .collect();
        let target = directory.join(NAME);
        let _ = fs::remove_file(&target);
        pack(&images, &target).unwrap();

        let bytes = fs::read(&target).unwrap();
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        assert_eq!(word(16), 1, "timestamps in milliseconds");
        assert_eq!([word(64), word(72), word(80)], [0, 1_640, 9_160]);
        let index = PreviewIndex::read(&target).await.unwrap();
        let nearest: Vec<usize> = [1_000, 5_000, 6_000]
            .into_iter()
            .map(|at| index.nearest(at))
            .collect();
        assert_eq!(nearest, [1, 1, 2]);
        fs::remove_dir_all(&directory).unwrap();
    }

    #[tokio::test]
    async fn reads_back_the_picture_shown_nearest_a_time() {
        let directory =
            std::env::temp_dir().join(format!("klapz-scanner-bif-read-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let images: Vec<(u32, PathBuf)> = (0..3_u8)
            .map(|number| {
                let image = directory.join(format!("img-{number}.jpg"));
                fs::write(&image, vec![number; usize::from(number) + 1]).unwrap();
                (u32::from(number) * 2_000, image)
            })
            .collect();
        let target = directory.join(NAME);
        let _ = fs::remove_file(&target);
        pack(&images, &target).unwrap();

        let index = PreviewIndex::read(&target).await.unwrap();
        assert_eq!(index.picture_count(), 3);
        let nearest: Vec<usize> = [0, 999, 1_000, 1_001, 3_000, 4_000, 60_000]
            .into_iter()
            .map(|at| index.nearest(at))
            .collect();
        assert_eq!(nearest, [0, 0, 0, 1, 1, 2, 2], "a tie goes to the earlier");
        assert_eq!(index.picture(&target, 2).await.unwrap(), [2, 2, 2]);
        assert!(index.picture(&target, 3).await.is_err());

        // Cut short, its index points past its end.
        let bytes = fs::read(&target).unwrap();
        fs::write(&target, &bytes[..bytes.len() - 2]).unwrap();
        assert!(matches!(
            PreviewIndex::read(&target).await,
            Err(ScanError::Output { .. })
        ));
        fs::write(
            &target,
            b"not a BIF at all, though long enough to hold a header of 64 bytes",
        )
        .unwrap();
        assert!(PreviewIndex::read(&target).await.is_err());
        fs::remove_dir_all(&directory).unwrap();
    }
}
