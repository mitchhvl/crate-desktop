//! Writes what is known about a track into its file, in the form DJ programs look for it.
//!
//! ffmpeg can tag files too, but not all formats, and not all fields: no cover in WAV, no
//! key or tempo in most. Done here, every format gets the same treatment.

use std::path::Path;

use lofty::TextEncoding;
use lofty::config::WriteOptions;
use lofty::error::FileEncodingError;
use lofty::id3::v2::{Frame, FrameId, Id3v2Tag, TextInformationFrame};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::tag::{ItemKey, Tag, TagExt, TagType};

use crate::error::{Error, Result};
use crate::key::KeyNotation;
use crate::model::{Format, TrackMeta};
use crate::naming::remixer;

/// "128", or "126.43" if it is not a whole number.
pub fn tempo(bpm: f64) -> String {
    let text = format!("{bpm:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn fill(tag: &mut Tag, meta: &TrackMeta, notation: KeyNotation, cover: Option<Vec<u8>>) {
    let mut put = |key: ItemKey, value: Option<String>| {
        let value = value.map(|v| v.chars().filter(|c| !c.is_control()).collect::<String>());
        if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
            tag.insert_text(key, value);
        }
    };
    put(ItemKey::TrackTitle, Some(meta.title.clone()));
    put(ItemKey::TrackArtist, meta.artist());
    put(ItemKey::AlbumTitle, meta.album.clone());
    put(ItemKey::AlbumArtist, meta.album_artist.clone());
    put(ItemKey::RecordingDate, meta.date.clone());
    put(ItemKey::TrackNumber, meta.number.map(|n| n.to_string()));
    put(ItemKey::Isrc, meta.isrc.clone());
    put(ItemKey::Genre, meta.genre.clone());
    put(ItemKey::Label, meta.label.clone());
    put(ItemKey::Remixer, remixer(&meta.title));
    put(ItemKey::InitialKey, meta.key.map(|key| notation.write(key)));
    if let Some(data) = cover {
        let kind = if data.starts_with(b"\x89PNG") { MimeType::Png } else { MimeType::Jpeg };
        tag.push_picture(Picture::unchecked(data).pic_type(PictureType::CoverFront).mime_type(kind).build());
    }
}

/// Replace whatever tags the file has by ours.
pub fn write(
    path: &Path,
    format: Format,
    meta: &TrackMeta,
    notation: KeyNotation,
    cover: Option<Vec<u8>>,
) -> Result<()> {
    let options = WriteOptions::new();
    let bpm = meta.bpm.filter(|b| b.is_finite() && *b > 0.0);
    let result: std::result::Result<(), FileEncodingError> = match format {
        Format::Mp3 | Format::Aiff | Format::Wav => {
            let mut tag = Tag::new(TagType::Id3v2);
            fill(&mut tag, meta, notation, cover);
            let mut tag = Id3v2Tag::from(tag);
            if let Some(bpm) = bpm {
                // The standard says whole numbers, but every DJ program reads decimals.
                let id = FrameId::Valid("TBPM".into());
                tag.insert(Frame::Text(TextInformationFrame::new(id, TextEncoding::UTF8, tempo(bpm))));
            }
            // CDJs and Windows do not read version 2.4. In WAV files the lower case
            // name is what most programs write.
            let mut options = options.uppercase_id3v2_chunk(format != Format::Wav);
            tag.save_to_path(path, options.use_id3v23(true))
        }
        Format::M4a => {
            let mut tag = Tag::new(TagType::Mp4Ilst);
            fill(&mut tag, meta, notation, cover);
            if let Some(bpm) = bpm {
                // The official field only holds whole numbers.
                tag.insert_text(ItemKey::IntegerBpm, bpm.round().to_string());
                if tempo(bpm).contains('.') {
                    tag.insert_text(ItemKey::Bpm, tempo(bpm));
                }
            }
            tag.save_to_path(path, options)
        }
        Format::Flac | Format::Opus => {
            let mut tag = Tag::new(TagType::VorbisComments);
            fill(&mut tag, meta, notation, cover);
            if let Some(bpm) = bpm {
                tag.insert_text(ItemKey::Bpm, tempo(bpm));
            }
            tag.save_to_path(path, options)
        }
    };
    result.map_err(|err| Error::Tool { message: "The track could not be tagged".into(), log: err.to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tempos_are_as_short_as_possible() {
        assert_eq!(
            [128.0, 126.5, 126.43, 126.999, 100.0].map(tempo),
            ["128", "126.5", "126.43", "127", "100"].map(str::to_owned)
        );
    }
}
