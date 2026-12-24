//! Reading lyrics embedded in a media file's tags.
//!
//! The server prefers a sidecar `.lrc` file and falls back to what the audio
//! file itself carries. ID3v2 files keep synchronized lyrics in a `SYLT` frame
//! and unsynchronized lyrics in a `USLT` frame, both parsed from the raw frames
//! because `lofty` has no typed variant for `SYLT`; every other container
//! carries the text in its ordinary lyrics tag (`LYRICS`, `©lyr`, `LYRICS` in
//! APE).
//!
//! The blocking tag reads run on a blocking thread, so [`read_lyrics`] is
//! asynchronous like the rest of the crate.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use lofty::aac::AacFile;
use lofty::config::ParseOptions;
use lofty::file::{AudioFile, FileType, TaggedFileExt};
use lofty::id3::v2::{
    Frame, Id3v2Tag, SyncTextContentType, SynchronizedTextFrame, TimestampFormat,
};
use lofty::iff::aiff::AiffFile;
use lofty::iff::wav::WavFile;
use lofty::mpeg::MpegFile;
use lofty::tag::ItemKey;

/// Lyrics text embedded in a media file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbeddedText {
    /// Synchronized lines as `(start milliseconds, text)` pairs, from an ID3v2
    /// `SYLT` frame.
    Synced(Vec<(u32, String)>),
    /// Unsynced lyric text, from a tag that carries the words as one block.
    Text(String),
}

/// One lyrics document embedded in a media file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedLyrics {
    /// The document's text.
    pub text: EmbeddedText,
    /// ISO 639 language code, when the source named one.
    pub language: Option<String>,
}

/// Reads every lyrics document embedded in the audio file at `path`.
///
/// ID3v2 files are read for `SYLT` (synchronized) and `USLT` (unsynchronized)
/// frames; every other container is read for the lyrics text tag its tag
/// format carries. Synchronized entries come first, then text entries, and
/// exact duplicate documents are dropped.
///
/// # Parameters
///
/// - `path`: the audio file to read.
///
/// # Returns
///
/// The embedded documents in order, or an empty vector when the file cannot be
/// read or carries no lyrics.
pub async fn read_lyrics(path: &Path) -> Vec<EmbeddedLyrics> {
    let owned = path.to_path_buf();
    match tokio::task::spawn_blocking(move || read_blocking(&owned)).await {
        Ok(documents) => documents,
        Err(error) => {
            tracing::debug!(
                target: "hearthsound::media",
                path = %path.display(),
                error = %error,
                "reading embedded lyrics failed"
            );
            Vec::new()
        }
    }
}

/// Reads the embedded lyrics on the calling thread.
///
/// # Parameters
///
/// - `path`: the audio file to read.
///
/// # Returns
///
/// The documents, or an empty vector when the file cannot be parsed.
fn read_blocking(path: &Path) -> Vec<EmbeddedLyrics> {
    let file_type = match crate::probe::detect_file_type(path) {
        Ok(file_type) => file_type,
        Err(error) => {
            tracing::debug!(
                target: "hearthsound::media",
                path = %path.display(),
                error = %error,
                "embedded lyrics: the file type could not be read"
            );
            return Vec::new();
        }
    };
    match file_type {
        FileType::Mpeg | FileType::Aac | FileType::Aiff | FileType::Wav => {
            read_id3v2(path, file_type)
        }
        _ => read_tag_text(path),
    }
}

/// Reads the `SYLT` and `USLT` frames of an ID3v2 file.
///
/// # Parameters
///
/// - `path`: the audio file to read.
/// - `file_type`: the container `lofty` detected.
///
/// # Returns
///
/// Synchronized documents first, then unsynchronized ones, without duplicates.
fn read_id3v2(path: &Path, file_type: FileType) -> Vec<EmbeddedLyrics> {
    let tag = match file_type {
        FileType::Mpeg => tags_only::<MpegFile>(path).and_then(|file| parse_id3v2(file.id3v2())),
        FileType::Aac => tags_only::<AacFile>(path).and_then(|file| parse_id3v2(file.id3v2())),
        FileType::Aiff => tags_only::<AiffFile>(path).and_then(|file| parse_id3v2(file.id3v2())),
        FileType::Wav => tags_only::<WavFile>(path).and_then(|file| parse_id3v2(file.id3v2())),
        _ => None,
    };
    tag.unwrap_or_default()
}

/// Parses one ID3v2 tag's lyrics frames.
///
/// # Parameters
///
/// - `tag`: the tag to read, when the file carries one.
///
/// # Returns
///
/// The synchronized frames' documents followed by the unsynchronized frames'
/// documents.
fn parse_id3v2(tag: Option<&Id3v2Tag>) -> Option<Vec<EmbeddedLyrics>> {
    let tag = tag?;
    let mut synced = Vec::new();
    let mut texts = Vec::new();
    for frame in tag {
        match frame {
            Frame::Binary(binary) if binary.id().as_str() == "SYLT" => {
                let Ok(parsed) = SynchronizedTextFrame::parse(&binary.data, binary.flags()) else {
                    continue;
                };
                if parsed.timestamp_format != TimestampFormat::MS
                    || !matches!(
                        parsed.content_type,
                        SyncTextContentType::Lyrics | SyncTextContentType::TextTranscription
                    )
                    || parsed.content.is_empty()
                {
                    continue;
                }
                synced.push(EmbeddedLyrics {
                    text: EmbeddedText::Synced(parsed.content),
                    language: language(&parsed.language),
                });
            }
            Frame::UnsynchronizedText(unsync) => {
                if unsync.content.is_empty() {
                    continue;
                }
                texts.push(EmbeddedLyrics {
                    text: EmbeddedText::Text(unsync.content.to_string()),
                    language: language(&unsync.language),
                });
            }
            _ => {}
        }
    }
    Some(dedupe(synced.into_iter().chain(texts).collect()))
}

/// Reads the lyrics text tags of a container other than ID3v2.
///
/// # Parameters
///
/// - `path`: the audio file to read.
///
/// # Returns
///
/// One text document per non-empty `LYRICS` or `UNSYNCEDLYRICS` value, without
/// duplicates.
fn read_tag_text(path: &Path) -> Vec<EmbeddedLyrics> {
    let Ok(file) = lofty::read_from_path(path) else {
        tracing::debug!(
            target: "hearthsound::media",
            path = %path.display(),
            "embedded lyrics: the tag could not be read"
        );
        return Vec::new();
    };
    let mut documents = Vec::new();
    for tag in file.tags() {
        for key in [ItemKey::Lyrics, ItemKey::UnsyncLyrics] {
            if let Some(text) = tag.get_string(key).filter(|text| !text.is_empty()) {
                documents.push(EmbeddedLyrics {
                    text: EmbeddedText::Text(text.to_owned()),
                    language: None,
                });
            }
        }
    }
    dedupe(documents)
}

/// Drops documents whose text duplicates an earlier document's text.
///
/// # Parameters
///
/// - `documents`: the documents in the order they were read.
///
/// # Returns
///
/// The documents without exact duplicates.
fn dedupe(documents: Vec<EmbeddedLyrics>) -> Vec<EmbeddedLyrics> {
    let mut kept: Vec<EmbeddedLyrics> = Vec::with_capacity(documents.len());
    for document in documents {
        if !kept.iter().any(|existing| existing.text == document.text) {
            kept.push(document);
        }
    }
    kept
}

/// Turns a three-byte ID3 language code into a language tag.
///
/// # Parameters
///
/// - `bytes`: the frame's language bytes.
///
/// # Returns
///
/// The lowercase three-letter code, or `None` when the bytes are not ASCII
/// letters.
fn language(bytes: &[u8; 3]) -> Option<String> {
    if bytes.iter().all(u8::is_ascii_alphabetic) {
        String::from_utf8(bytes.to_vec())
            .ok()
            .map(|code| code.to_ascii_lowercase())
    } else {
        None
    }
}

/// Reads a file's tags only, skipping frame decoding.
///
/// # Parameters
///
/// - `path`: the file to read.
///
/// # Returns
///
/// The parsed file, or `None` when it cannot be parsed.
fn tags_only<T: AudioFile>(path: &Path) -> Option<T> {
    let file = File::open(path).ok()?;
    T::read_from(
        &mut BufReader::new(file),
        ParseOptions::new().read_properties(false),
    )
    .ok()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use hearthsound_test_support::audio::{AudioFixture, AudioFormat};
    use lofty::TextEncoding;
    use lofty::config::WriteOptions;
    use lofty::id3::v2::{BinaryFrame, FrameId, UnsynchronizedTextFrame};
    use lofty::ogg::tag::VorbisComments;
    use lofty::prelude::TagExt;

    /// Writes a SYLT frame and a USLT frame into a generated MP3 and reads
    /// both back.
    #[tokio::test]
    async fn reads_synced_and_unsynchronized_frames_from_an_mp3() {
        let dir = tempfile::tempdir().unwrap();
        let path = AudioFixture::new(AudioFormat::Mp3Cbr)
            .seconds(1.0)
            .file_name("lyrics.mp3")
            .write_into(dir.path())
            .await
            .unwrap();

        let synced = SynchronizedTextFrame::new(
            TextEncoding::UTF8,
            *b"eng",
            TimestampFormat::MS,
            SyncTextContentType::Lyrics,
            None,
            vec![(1000, "First".to_owned()), (3000, "Second".to_owned())],
        );
        let data = synced.as_bytes(WriteOptions::default()).unwrap();
        let mut tag = Id3v2Tag::new();
        tag.insert(Frame::Binary(BinaryFrame::new(
            FrameId::new("SYLT").unwrap(),
            data,
        )));
        tag.insert(Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
            TextEncoding::UTF8,
            *b"eng",
            "",
            "Plain line",
        )));
        tag.save_to_path(&path, WriteOptions::default()).unwrap();

        let documents = read_lyrics(&path).await;

        assert_eq!(
            documents,
            vec![
                EmbeddedLyrics {
                    text: EmbeddedText::Synced(vec![
                        (1000, "First".to_owned()),
                        (3000, "Second".to_owned()),
                    ]),
                    language: Some("eng".to_owned()),
                },
                EmbeddedLyrics {
                    text: EmbeddedText::Text("Plain line".to_owned()),
                    language: Some("eng".to_owned()),
                },
            ]
        );
    }

    /// Writes a `LYRICS` Vorbis comment into a generated FLAC and reads it
    /// back.
    #[tokio::test]
    async fn reads_the_lyrics_tag_from_a_flac() {
        let dir = tempfile::tempdir().unwrap();
        let path = AudioFixture::new(AudioFormat::Flac)
            .seconds(1.0)
            .file_name("lyrics.flac")
            .write_into(dir.path())
            .await
            .unwrap();

        let mut comments = VorbisComments::default();
        comments.insert("LYRICS".to_owned(), "[00:01.00]Tagged line".to_owned());
        comments
            .save_to_path(&path, WriteOptions::default())
            .unwrap();

        let documents = read_lyrics(&path).await;

        assert_eq!(
            documents,
            vec![EmbeddedLyrics {
                text: EmbeddedText::Text("[00:01.00]Tagged line".to_owned()),
                language: None,
            }]
        );
    }
}
