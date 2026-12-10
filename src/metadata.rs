//! Read embedded tags only; no tag-write or archive-extraction API.
use crate::Track;
use lofty::{config::ParseOptions, file::{FileType, TaggedFileExt}, prelude::Accessor, probe::Probe, tag::ItemKey};
use std::{fs, io::{Cursor, Read, Seek}, path::{Path, PathBuf}, sync::atomic::{AtomicBool, Ordering}};

#[derive(Default, Debug)]
struct Tags { artist: Option<String>, title: Option<String>, disc_id: Option<String> }
fn clean(value: Option<std::borrow::Cow<'_, str>>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}
fn parse<R: Read + Seek>(reader: R, kind: FileType) -> Result<Tags,String> {
    let tagged = Probe::with_file_type(reader, kind).options(ParseOptions::new().read_properties(false).read_cover_art(false)).read().map_err(|e|e.to_string())?;
    let mut tags = Tags::default();
    for tag in tagged.primary_tag().into_iter().chain(tagged.tags().iter()) {
        if tags.artist.is_none() { tags.artist = clean(tag.artist()); }
        if tags.title.is_none() { tags.title = clean(tag.title()); }
        if tags.disc_id.is_none() {
            tags.disc_id = tag.get_string(ItemKey::CatalogNumber).map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned);

        }
    }
    Ok(tags)
}
fn read_path(path: &Path) -> Result<Tags,String> {
    // The open mode is read-only, even when the caller can write the file.
    let file = fs::File::open(path).map_err(|e|e.to_string())?;
    let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    let kind = if ext == "mp4" { FileType::Mp4 } else { FileType::Mpeg };
    parse(file,kind)
}
const ZIP_MEMBER_LIMIT: u64 = 64 * 1024 * 1024;
fn read_zip(path: &Path, cancel: &AtomicBool) -> Result<Tags,String> {
    let mut zip = zip::ZipArchive::new(fs::File::open(path).map_err(|e|e.to_string())?).map_err(|e|e.to_string())?;
    if zip.len() > 10_000 { return Err("ZIP has too many entries for tag scanning.".into()); }
    let mut audio = Vec::new();
    let mut graphics = std::collections::HashSet::new();
    for index in 0..zip.len() {
        if cancel.load(Ordering::Relaxed) { return Err("Canceled".into()); }
        let entry=zip.by_index(index).map_err(|e|e.to_string())?;
        if entry.is_dir() { continue; }
        let name=entry.name().replace('\\',"/"); let p=Path::new(&name);
        let ext=p.extension().unwrap_or_default().to_string_lossy().to_lowercase();
        let key=(p.parent().unwrap_or(Path::new("")).to_string_lossy().to_lowercase(), p.file_stem().unwrap_or_default().to_string_lossy().to_lowercase());
        if ext=="mp3" { audio.push((index,key)); } else if ext=="cdg" { graphics.insert(key); }
    }
    let stem=path.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
    let paired:Vec<_>=audio.iter().filter(|(_,key)|graphics.contains(key)).collect();
    let exact:Vec<_>=paired.iter().copied().filter(|(_,(_,name))|name==&stem).collect();
    let chosen=if exact.len()==1 {exact[0]} else if paired.len()==1 {paired[0]} else if paired.is_empty() && audio.len()==1 {&audio[0]} else { return Err("ZIP audio selection is ambiguous or no MP3 was found.".into()); };
    let mut entry=zip.by_index(chosen.0).map_err(|e|e.to_string())?;
    if entry.size()>ZIP_MEMBER_LIMIT {return Err("ZIP MP3 exceeds the 64 MiB metadata scan limit.".into());}
    let mut bytes=Vec::new(); let mut chunk=[0u8;65536];
    loop {
        if cancel.load(Ordering::Relaxed) { return Err("Canceled".into()); }
        let n=entry.read(&mut chunk).map_err(|e|e.to_string())?;
        if n==0 {break;}
        if bytes.len()+n>ZIP_MEMBER_LIMIT as usize {return Err("ZIP MP3 exceeds the metadata scan limit.".into());}
        bytes.extend_from_slice(&chunk[..n]);
    }
    parse(Cursor::new(bytes),FileType::Mpeg)
}

/// Keep one folder's MP3 lookup while scanning, avoiding a directory walk per CDG.
#[derive(Default)]
pub struct MetadataReader {
    folder: Option<PathBuf>,
    audio: std::collections::HashMap<String, Vec<PathBuf>>,
    error: Option<String>,
}
impl MetadataReader {
    fn partner(&mut self, path: &Path, cancel: &AtomicBool) -> Result<PathBuf,String> {
        let folder=path.parent().ok_or("No containing folder")?;
        if self.folder.as_deref()!=Some(folder) {
            self.folder=Some(folder.into());self.audio.clear();self.error=None;
            match fs::read_dir(folder) {
                Ok(entries)=>for entry in entries {
                    if cancel.load(Ordering::Relaxed) {self.error=Some("Canceled".into());break;}
                    match entry {
                        Ok(entry)=>{
                            let p=entry.path();
                            if p.extension().unwrap_or_default().to_string_lossy().eq_ignore_ascii_case("mp3") {
                                match entry.metadata() {
                                    Ok(meta) if meta.is_file()=>{self.audio.entry(p.file_stem().unwrap_or_default().to_string_lossy().to_lowercase()).or_default().push(p);},
                                    Ok(_)=>(), Err(e)=>self.error=Some(e.to_string()),
                                }
                            }
                        },
                        Err(e)=>self.error=Some(e.to_string()),
                    }
                },
                Err(e)=>self.error=Some(e.to_string()),
            }
        }
        if let Some(error)=&self.error {return Err(format!("Cannot inspect MP3 partners: {error}"));}
        let key=path.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
        let partners=self.audio.get(&key).map(Vec::as_slice).unwrap_or(&[]);
        if partners.len()!=1 {return Err(format!("Expected one MP3 partner, found {}",partners.len()));}
        Ok(partners[0].clone())
    }
    pub fn read_into(&mut self, track: &mut Track, cancel: &AtomicBool) -> Option<String> {

    let ext=track.path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    let result=match ext.as_str() {
        "cdg" => self.partner(&track.path,cancel).and_then(|partner|read_path(&partner)),
        "zip" => read_zip(&track.path,cancel),
        "mp3" | "mp4" => read_path(&track.path),
        _ => Err("Unsupported tag source".into()),
    };
    match result {
        Ok(tags) => {
            let mut used=Vec::new();let mut fallback=Vec::new();
            if let Some(artist)=tags.artist {track.artist=artist;used.push("artist");} else {fallback.push("artist");}
            if let Some(title)=tags.title {track.title=title;used.push("title");} else {fallback.push("title");}
            if let Some(disc)=tags.disc_id {track.disc_id=disc;used.push("DiscID/catalog number");} else {fallback.push("DiscID");}
            track.metadata_note=Some(format!("Tags: {}. Filename fallback (DISCID - Artist - Title): {}.",if used.is_empty(){"none".into()}else{used.join(", ")},if fallback.is_empty(){"none".into()}else{fallback.join(", ")}));
            if used.is_empty() { Some(format!("{}: no usable artist/title/DiscID tags; filename fallback used.",track.path.display())) } else {None}
        },
        Err(error) => {
            track.metadata_note=Some(format!("Tags unavailable: {error}. Using filename fallback (DISCID - Artist - Title)."));
            if cancel.load(Ordering::Relaxed) {None} else {Some(format!("{}: tags unavailable ({error}); filename fallback used.",track.path.display()))}
        },
    }
}

}

pub fn read_into(track: &mut Track, cancel: &AtomicBool) -> Option<String> {
    MetadataReader::default().read_into(track,cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lofty::{config::WriteOptions, id3::v2::Id3v2Tag, tag::{TagExt,Tag,TagType,TagItem,ItemValue}};
    use std::io::Write;
    fn mp3_bytes(artist: Option<&str>, title: Option<&str>) -> Vec<u8> {
        let mut tag=Id3v2Tag::default();
        if let Some(value)=artist {tag.set_artist(value.into());}
        if let Some(value)=title {tag.set_title(value.into());}
        let mut bytes=Vec::new();tag.dump_to(&mut bytes,WriteOptions::default()).unwrap();
        // Minimal frame bytes; properties/audio decoding are deliberately disabled.
        bytes.extend_from_slice(&[0xff,0xfb,0x50,0xc4]);bytes.extend([0;208]);bytes
    }
    fn zip_bytes(path:&Path, entries:&[(&str,&[u8])]) {
        let mut zip=zip::ZipWriter::new(fs::File::create(path).unwrap());
        for (name,bytes) in entries {zip.start_file(*name,zip::write::SimpleFileOptions::default()).unwrap();zip.write_all(bytes).unwrap();}
        zip.finish().unwrap();
    }
    #[test]
    fn reads_tagged_loose_pair_without_touching_either_file() {
        let dir=tempfile::tempdir().unwrap();let cdg=dir.path().join("D1 - Filename Artist - Filename Title.cdg");let mp3=cdg.with_extension("MP3");
        fs::write(&cdg,b"graphics").unwrap();let bytes=mp3_bytes(Some("Beyoncé"),Some("Tagged Song"));fs::write(&mp3,&bytes).unwrap();
        let mut track=Track::from_pattern(cdg.clone(),crate::Pattern::FileMetadata);
        assert_eq!(read_into(&mut track,&AtomicBool::new(false)),None);
        assert_eq!((track.disc_id.as_str(),track.artist.as_str(),track.title.as_str()),("D1","Beyoncé","Tagged Song"));
        assert_eq!(fs::read(cdg).unwrap(),b"graphics");assert_eq!(fs::read(mp3).unwrap(),bytes);
    }
    #[test]
    fn partial_tags_use_filename_fallback_per_field() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("D2 - Filename Artist - Filename Title.mp3");
        fs::write(&path,mp3_bytes(Some("Tag Artist"),None)).unwrap();
        let mut track=Track::from_pattern(path,crate::Pattern::FileMetadata);read_into(&mut track,&AtomicBool::new(false));
        assert_eq!(track.artist,"Tag Artist");assert_eq!(track.title,"Filename Title");assert_eq!(track.disc_id,"D2");
        assert!(track.metadata_note.unwrap().contains("title, DiscID"));
    }
    #[test]
    fn reads_nested_zip_audio_in_memory_and_preserves_archive() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("D3 - Name Artist - Name Title.zip");let audio=mp3_bytes(Some("Zip Artist"),Some("Zip Title"));
        zip_bytes(&path,&[("../../nested/song.mp3",&audio),("../../nested/song.cdg",b"graphics")]);let before=fs::read(&path).unwrap();
        let mut track=Track::from_pattern(path.clone(),crate::Pattern::FileMetadata);assert!(read_into(&mut track,&AtomicBool::new(false)).is_none());
        assert_eq!(track.artist,"Zip Artist");assert_eq!(track.title,"Zip Title");
        assert_eq!(fs::read(path).unwrap(),before);assert_eq!(fs::read_dir(dir.path()).unwrap().count(),1);
    }
    #[test]
    fn ambiguous_zip_and_bad_tags_fall_back_without_dropping_track() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("D4 - Fallback Artist - Fallback Title.zip");let audio=mp3_bytes(Some("Should not choose"),Some("Song"));
        zip_bytes(&path,&[("a.mp3",&audio),("a.cdg",b"g"),("b.mp3",&audio),("b.cdg",b"g")]);
        let mut track=Track::from_pattern(path.clone(),crate::Pattern::FileMetadata);assert!(read_into(&mut track,&AtomicBool::new(false)).is_some());
        assert_eq!(track.artist,"Fallback Artist");assert!(track.metadata_note.unwrap().contains("ambiguous"));
        fs::write(&path,b"not a zip").unwrap();let mut track=Track::from_pattern(path.clone(),crate::Pattern::FileMetadata);assert!(read_into(&mut track,&AtomicBool::new(false)).is_some());
        assert_eq!(track.title,"Fallback Title");assert_eq!(fs::read(path).unwrap(),b"not a zip");
    }
    #[test]
    fn mp4_tag_atoms_are_read_without_properties() {
        fn atom(name:&[u8;4], data:Vec<u8>)->Vec<u8>{let mut bytes=((8+data.len())as u32).to_be_bytes().to_vec();bytes.extend(name);bytes.extend(data);bytes}
        let mut tag=lofty::mp4::Ilst::new();tag.set_artist("MP4 Artist".into());tag.set_title("MP4 Title".into());
        let mut ilst=Vec::new();tag.dump_to(&mut ilst,WriteOptions::default()).unwrap();
        let mut meta=vec![0;4];meta.extend(ilst);
        let mut bytes=atom(b"ftyp",b"isom\0\0\0\0isom".to_vec());bytes.extend(atom(b"moov",atom(b"udta",atom(b"meta",meta))));
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("D5 - Name - Name.mp4");fs::write(&path,&bytes).unwrap();
        let mut track=Track::from_pattern(path.clone(),crate::Pattern::FileMetadata);assert_eq!(read_into(&mut track,&AtomicBool::new(false)),None);
        assert_eq!(track.artist,"MP4 Artist");assert_eq!(track.title,"MP4 Title");assert_eq!(fs::read(path).unwrap(),bytes);
    }
    #[test]
    fn catalog_number_is_used_instead_of_album_or_disc_index() {
        let mut generic=Tag::new(TagType::Id3v2);generic.set_artist("Artist".into());generic.set_title("Title".into());generic.set_album("Album is not a DiscID".into());generic.set_disk(2);
        generic.insert(TagItem::new(ItemKey::CatalogNumber,ItemValue::Text("SC1234".into())));
        let tag:Id3v2Tag=generic.into();let mut bytes=Vec::new();tag.dump_to(&mut bytes,WriteOptions::default()).unwrap();bytes.extend([0xff,0xfb,0x50,0xc4]);bytes.extend([0;208]);
        let tags=parse(Cursor::new(bytes),FileType::Mpeg).unwrap();assert_eq!(tags.disc_id.as_deref(),Some("SC1234"));
    }
    #[test]
    fn folder_scan_reads_tags_only_for_metadata_layout_and_can_cancel() {
        let dir=tempfile::tempdir().unwrap();let cdg=dir.path().join("D1 - Name Artist - Name Title.cdg");fs::write(&cdg,b"g").unwrap();fs::write(cdg.with_extension("mp3"),mp3_bytes(Some("Tag Artist"),Some("Tag Title"))).unwrap();
        let mut root=crate::Root {path:dir.path().canonicalize().unwrap(),pattern:crate::Pattern::DiscidArtistTitle};
        assert_eq!(crate::scan_roots(&[root.clone()]).tracks[0].artist,"Name Artist");
        root.pattern=crate::Pattern::FileMetadata;let result=crate::scan_roots(&[root.clone()]);assert_eq!(result.tracks[0].artist,"Tag Artist");
        let decoded=crate::decode_library(&serde_json::to_vec(&crate::Library{roots:vec![root.clone()],tracks:result.tracks}).unwrap()).unwrap();assert_eq!(decoded.tracks[0].artist,"Tag Artist");assert!(decoded.tracks[0].metadata_note.is_some());
        assert!(crate::scan_roots_controlled(&[root],&AtomicBool::new(true), |_|{}).cancelled);
    }
}
