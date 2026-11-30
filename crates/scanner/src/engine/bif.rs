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

/// Draws a frame every `interval_s` seconds with the reference's own command — key frames
/// only, fitted inside 320×240, JPEG quality 3 — and packs them into `out/index-sd.bif`.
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
    out: &Path,
) -> Result<Produced, ScanError> {
    let picture = Picture::of(tools, path)
        .await?
        .ok_or_else(|| ScanError::Unsupported("the file has no video track".to_owned()))?;
    let directory = output_directory(out)?;
    let frames = directory.join("bif-frames");
    fs::create_dir(&frames).map_err(|source| ScanError::File {
        path: frames.clone(),
        source,
    })?;
    let result = extract_and_pack(tools, path, &picture, interval_s, &directory, &frames).await;
    // The frames are an intermediate; whatever happened, they do not stay behind.
    let _ = fs::remove_dir_all(&frames);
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
    directory: &Path,
    frames: &Path,
) -> Result<u32, ScanError> {
    let filter = format!(
        "[0:V:0] fps=fps={:.6}:round=up,scale=w=320:h=240:force_original_aspect_ratio=decrease [out]",
        1.0 / f64::from(interval_s)
    );
    run(
        "ffmpeg",
        Command::new(&tools.ffmpeg)
            .args(["-hide_banner", "-nostats", "-loglevel", "error"])
            .args(picture.decoder())
            .args(["-skip_frame:v", "nokey", "-i"])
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
            ])
            .arg(input(&frames.join("img-%06d.jpg"))),
    )
    .await?;
    let mut images: Vec<PathBuf> = fs::read_dir(frames)
        .map_err(|source| ScanError::File {
            path: frames.to_owned(),
            source,
        })?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    // ffmpeg numbers them with leading zeros, so the names sort in frame order.
    images.sort();
    let target = directory.join(NAME);
    pack(&images, interval_s, &target).map_err(|source| ScanError::File {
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

    /// How far apart the pictures are, in milliseconds: the time of the second, as the
    /// first is at 0. `None` for a single picture.
    pub fn interval_ms(&self) -> Option<u64> {
        self.times_ms.get(1).map(|second| second - self.times_ms[0])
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
/// `(0xFFFFFFFF, end)`, then the JPEGs back to back. Timestamps are in the header's unit,
/// which a separation of 0 makes one second, as the reference writes it.
fn pack(images: &[PathBuf], interval_s: u32, target: &Path) -> std::io::Result<u32> {
    let too_large =
        || std::io::Error::new(std::io::ErrorKind::InvalidData, "a BIF is limited to 4 GiB");
    let count = u32::try_from(images.len()).map_err(|_| too_large())?;
    let mut sizes = Vec::with_capacity(images.len());
    for image in images {
        sizes.push(fs::metadata(image)?.len());
    }
    let mut offset = (HEADER_LENGTH + (images.len() + 1) * 8) as u64;
    let mut index = Vec::with_capacity((images.len() + 1) * 8);
    for (number, size) in (0..count).zip(&sizes) {
        index.extend_from_slice(&(number * interval_s).to_le_bytes());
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
    file.write_all(&header)?;
    file.write_all(&index)?;
    for image in images {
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

        assert_eq!(pack(&[first, second], 2, &target).unwrap(), 2);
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
    async fn reads_back_the_picture_shown_nearest_a_time() {
        let directory =
            std::env::temp_dir().join(format!("klapz-scanner-bif-read-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let images: Vec<PathBuf> = (0..3_u8)
            .map(|number| {
                let image = directory.join(format!("img-{number:06}.jpg"));
                fs::write(&image, vec![number; usize::from(number) + 1]).unwrap();
                image
            })
            .collect();
        let target = directory.join(NAME);
        let _ = fs::remove_file(&target);
        pack(&images, 2, &target).unwrap();

        let index = PreviewIndex::read(&target).await.unwrap();
        assert_eq!(index.picture_count(), 3);
        assert_eq!(index.interval_ms(), Some(2_000));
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
