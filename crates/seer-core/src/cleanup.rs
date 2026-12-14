//! What Clean Up would change in a file, and what a file holds at a glance.
//!
//! [`plan`] turns the person's [`Options`] into proposals for one file: the
//! names that could be put right and the streams the rules would leave out,
//! each with its reason. It only proposes; the person reviews the marks,
//! changes any of them, and [`edits`] turns what is left into the rewrite.
//!
//! Streams offers [`name_from_title`] one file at a time. File Names uses
//! [`suggestions`] instead, without reading streams or applying their rules.
//!
//! [`Counts`], [`describe`] and [`film`] are the summary: how many streams
//! of each kind a file has, what they are, and the title and year its path
//! gives it.

use crate::format;
use crate::naming;
use crate::probe::{MediaInfo, Stream, StreamKind};
use crate::recommend;
use crate::remux::Edits;
use crate::titles::{self, Fix, Reason, Target};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// A proposed file name, including conflicts so the review can explain them.
#[derive(Debug)]
pub struct Suggestion {
    pub name: String,
    pub conflict: Option<Conflict>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    Taken,
    Duplicate,
}

impl Suggestion {
    /// File Names can only ever issue a rename, even with stream rules set.
    pub fn edits(&self) -> Option<Edits> {
        self.conflict.is_none().then(|| Edits {
            file_name: Some(self.name.clone()),
            ..Edits::default()
        })
    }
}

/// The inspector's offline suggestion for each path, in order. Check the
/// disk and the batch: when several releases want the same name in one
/// folder, leave them all out. Compare conservatively on case-insensitive
/// volumes. The job checks the destination again when it runs.
pub fn suggestions(paths: &[PathBuf]) -> Vec<Option<Suggestion>> {
    let mut seen = HashMap::new();
    let mut proposals: Vec<Option<Suggestion>> = Vec::with_capacity(paths.len());
    for path in paths {
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(naming::suggest)
        else {
            proposals.push(None);
            continue;
        };
        let target = path.with_file_name(name.to_lowercase());
        let conflict = if crate::remux::renamed(path, &name).is_err() {
            Some(Conflict::Taken)
        } else if let Some(previous) = seen.insert(target, proposals.len()) {
            if let Some(other) = &mut proposals[previous] {
                other.conflict = Some(Conflict::Duplicate);
            }
            Some(Conflict::Duplicate)
        } else {
            None
        };
        proposals.push(Some(Suggestion { name, conflict }));
    }
    proposals
}

/// What to do with stream names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Names {
    /// Names stay as they are.
    Leave,
    /// Each name becomes the standard one for its stream.
    #[default]
    Standard,
    /// Names are removed.
    Remove,
}

impl Names {
    fn fix(self) -> Option<Fix> {
        match self {
            Names::Leave => None,
            Names::Standard => Some(Fix::Standard),
            Names::Remove => Some(Fix::Remove),
        }
    }
}

/// Which subtitles a file keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Subtitles {
    KeepAll,
    /// Only English ones, forced and SDH included. A subtitle that does not
    /// say its language is kept: there is no telling what it is.
    #[default]
    English,
}

/// The language [`Subtitles::English`] keeps, as [`format::language`] names it.
pub const KEPT_LANGUAGE: &str = "English";

/// What to do with a stream that duplicates a better one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Copies {
    #[default]
    Keep,
    /// Every video but the best, and for each audio language every track
    /// but the best ([`recommend::lower_quality`]).
    RemoveLower,
}

/// The rules Clean Up applies to every file. The person can still change
/// any single mark afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    pub names: Names,
    pub subtitles: Subtitles,
    pub copies: Copies,
}

/// Why a rule would leave a stream out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// A subtitle in a language other than the one kept.
    OtherLanguage,
    /// A better stream of the same kind and language stays.
    LowerQuality,
}

impl Why {
    pub fn label(self) -> &'static str {
        match self {
            Why::OtherLanguage => "Not in English",
            Why::LowerQuality => "A better copy stays",
        }
    }
}

/// A name that could change under the options in force.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rename {
    pub target: Target,
    /// The name now, when there is one.
    pub current: Option<String>,
    /// The name it would get. `None` removes it.
    pub new: Option<String>,
    /// Why the name was flagged. Flagged names are marked to begin with;
    /// the others are only on offer.
    pub flagged: Option<Reason>,
}

/// What Clean Up proposes for one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// Every name that could change, in stream order, the file's own first.
    pub renames: Vec<Rename>,
    /// The streams the rules would leave out, by index, each with its reason.
    pub removals: Vec<(usize, Why)>,
}

impl Plan {
    pub fn rename(&self, target: Target) -> Option<&Rename> {
        self.renames.iter().find(|rename| rename.target == target)
    }

    /// Why the rules would leave stream `index` out, if they would.
    pub fn removal(&self, index: usize) -> Option<Why> {
        self.removals
            .iter()
            .find(|(stream, _)| *stream == index)
            .map(|(_, why)| *why)
    }
}

/// What `options` propose for a file.
pub fn plan(info: &MediaInfo, options: &Options) -> Plan {
    let mut plan = Plan::default();
    if let Some(fix) = options.names.fix() {
        let issues = titles::review(info);
        let flagged = |target: Target| {
            issues
                .iter()
                .find(|issue| issue.target == target)
                .map(|issue| issue.reason)
        };
        // The file's own title is only touched when it is flagged: there is
        // no standard name for a film.
        if let Some(issue) = issues.iter().find(|i| i.target == Target::Container) {
            plan.renames.push(Rename {
                target: Target::Container,
                current: Some(issue.current.clone()),
                new: None,
                flagged: Some(issue.reason),
            });
        }
        for stream in &info.streams {
            let current = stream
                .title
                .as_deref()
                .map(str::trim)
                .filter(|title| !title.is_empty());
            let new = match fix {
                Fix::Standard => titles::standard_name(stream),
                Fix::Remove => None,
            };
            if new.as_deref() == current {
                continue;
            }
            let target = Target::Stream(stream.index);
            plan.renames.push(Rename {
                target,
                current: current.map(str::to_owned),
                new,
                flagged: flagged(target),
            });
        }
    }
    if options.subtitles == Subtitles::English {
        let others = recommend::other_subtitles(info, KEPT_LANGUAGE);
        plan.removals
            .extend(others.into_iter().map(|index| (index, Why::OtherLanguage)));
    }
    if options.copies == Copies::RemoveLower {
        let lower = recommend::lower_quality(info);
        plan.removals
            .extend(lower.into_iter().map(|index| (index, Why::LowerQuality)));
    }
    plan.removals.sort_by_key(|(index, _)| *index);
    plan.removals.dedup_by_key(|(index, _)| *index);
    plan
}

/// The rewrite that applies `renames` and leaves out the streams in
/// `remove`. A name on a stream that is going is not written.
pub fn edits<'a>(renames: impl IntoIterator<Item = &'a Rename>, remove: Vec<usize>) -> Edits {
    let mut edits = Edits {
        remove,
        ..Edits::default()
    };
    for rename in renames {
        match rename.target {
            Target::Container => edits.container_title = Some(rename.new.clone()),
            Target::Stream(index) if !edits.remove.contains(&index) => {
                edits.titles.insert(index, rename.new.clone());
            }
            Target::Stream(_) => {}
        }
    }
    edits
}

/// The name the title in a file's header gives it, its extension kept:
/// "Anjaan (2014).mkv" for a file titled "Anjaan.2014.1080p.BluRay" or
/// "Anjaan (2014)". Release tags are cut from the title as they are from a
/// file name, and what a file name can't hold is replaced. `None` when the
/// file has no title, its title carries a web address (a site's stamp, not
/// the film's name), or the file is already named so.
pub fn name_from_title(info: &MediaInfo, path: &Path) -> Option<String> {
    let title = info
        .tags
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("title"))
        .map(|(_, title)| title.trim())
        .filter(|title| !title.is_empty() && !titles::has_web_address(title))?;
    let stem = match naming::parse(title) {
        Some(identity) => identity.file_name(None),
        None => naming::sanitize(title),
    };
    if stem.is_empty() {
        return None;
    }
    let name = match path.extension() {
        Some(extension) => format!("{stem}.{}", extension.to_string_lossy()),
        None => stem,
    };
    let current = path.file_name()?.to_string_lossy();
    (name != current).then_some(name)
}

/// How many names `edits` writes.
pub fn names_written(edits: &Edits) -> usize {
    edits.titles.len() + usize::from(edits.container_title.is_some())
}

/// How many streams of each kind a file has. Cover art counts as video,
/// since that is how the file stores it; attachments and data are `other`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub video: usize,
    pub audio: usize,
    pub subtitle: usize,
    pub other: usize,
}

impl Counts {
    pub fn of(info: &MediaInfo) -> Counts {
        let mut counts = Counts::default();
        for stream in &info.streams {
            match stream.kind {
                StreamKind::Video => counts.video += 1,
                StreamKind::Audio => counts.audio += 1,
                StreamKind::Subtitle => counts.subtitle += 1,
                StreamKind::Attachment | StreamKind::Data => counts.other += 1,
            }
        }
        counts
    }

    pub fn total(&self) -> usize {
        self.video + self.audio + self.subtitle + self.other
    }
}

/// A stream in a few words, as the summary lists it: "1080p H.264", "Cover
/// art", "5.1 E-AC-3 Tamil", "English Forced". A subtitle that does not say
/// its language is named by its format.
pub fn stream_summary(stream: &Stream) -> String {
    let language = stream.language.as_deref().map(format::language);
    match stream.kind {
        StreamKind::Video if stream.flags.attached_picture => "Cover art".to_owned(),
        StreamKind::Video => {
            let name = format::video_name(&stream.codec, stream.width, stream.height);
            match stream.dynamic_range() {
                Some(range) => format!("{name} {range}"),
                None => name,
            }
        }
        StreamKind::Audio => {
            let name = format::audio_name(&stream.codec, stream.channels);
            match language {
                Some(language) => format!("{name} {language}"),
                None => name,
            }
        }
        StreamKind::Subtitle => {
            titles::standard_name(stream).unwrap_or_else(|| format::codec(&stream.codec))
        }
        StreamKind::Attachment | StreamKind::Data => format::codec(&stream.codec),
    }
}

/// The streams of `kind` in a file, each in a few words, in stream order.
pub fn describe(info: &MediaInfo, kind: StreamKind) -> Vec<String> {
    info.streams_of(kind).map(stream_summary).collect()
}

/// The film a path stands for: its title and the year it came out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Film {
    pub title: String,
    pub year: Option<u16>,
}

/// The title and year a path gives a film. The title is the file's name
/// without its release tags ("Anjaan" from "Anjaan (2014) [tmdbid-278258]
/// .mkv"), an episode keeping its number, or the name as it stands when
/// nothing can be told apart in it. The year is the one in the file's name;
/// failing that the one a folder above it is named with ("Anjaan (2014)"),
/// or the nearest folder that is nothing but a year ("2014").
pub fn film(path: &Path) -> Film {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let identity = naming::parse(&stem);
    let title = match &identity {
        Some(identity) => match identity.episode {
            Some((season, episode)) => {
                format!("{} S{season:02}E{episode:02}", identity.title)
            }
            None => identity.title.clone(),
        },
        None => stem,
    };
    let folders = || {
        path.ancestors()
            .skip(1)
            .filter_map(|folder| folder.file_name())
            .map(|name| name.to_string_lossy().into_owned())
    };
    let year = identity
        .and_then(|identity| identity.year)
        .or_else(|| folders().find_map(|name| naming::parse(&name)?.year))
        .or_else(|| folders().find_map(|name| bare_year(&name)));
    Film { title, year }
}

/// The year a folder is named, when its name is nothing else.
fn bare_year(name: &str) -> Option<u16> {
    let year: u16 = (name.len() == 4).then(|| name.parse().ok()).flatten()?;
    (1900..=2099).contains(&year).then_some(year)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_names_skip_collisions_and_only_rename_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("other")).unwrap();
        let paths = [
            "Dexter (2006) - S02E01 - It's Alive! (1080p BluRay x265 ImE).mkv",
            "Dexter.S02E02.1080p.mkv",
            "Dexter.S02E02.720p.mkv",
            "other/Dexter.S02E02.720p.mkv",
            "Dexter.S02E03.720p.mkv",
            "Dexter - S02E03.mkv",
            "unrecognised.mkv",
        ]
        .map(|name| root.join(name));
        for path in &paths {
            std::fs::write(path, b"video").unwrap();
        }
        let plan = suggestions(&paths);
        assert_eq!(plan[4].as_ref().unwrap().conflict, Some(Conflict::Taken));
        for i in [1, 2] {
            assert_eq!(
                plan[i].as_ref().unwrap().conflict,
                Some(Conflict::Duplicate)
            );
        }
        assert!(plan[5].is_none() && plan[6].is_none());
        let jobs: Vec<_> = paths
            .iter()
            .zip(plan)
            .filter_map(|(path, proposal)| Some((path.clone(), proposal?.edits()?)))
            .collect();
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().all(|(_, edits)| !edits.rewrites()));
        let outcome = crate::remux::rewrite_all(&jobs, &crate::job::Progress::default());
        assert_eq!(outcome.done, 2);
        assert_eq!(
            std::fs::read(root.join("Dexter (2006) - S02E01 - It's Alive!.mkv")).unwrap(),
            b"video"
        );
        assert!(root.join("other/Dexter - S02E02.mkv").exists());
        assert!(
            paths[1..3]
                .iter()
                .chain(&paths[4..])
                .all(|path| path.exists())
        );
    }

    fn stream(index: usize, kind: StreamKind, codec: &str) -> Stream {
        Stream::new(index, kind, codec)
    }

    fn subtitle(index: usize, language: Option<&str>, title: Option<&str>) -> Stream {
        Stream {
            language: language.map(str::to_owned),
            title: title.map(str::to_owned),
            ..stream(index, StreamKind::Subtitle, "subrip")
        }
    }

    fn audio(index: usize, codec: &str, language: &str, channels: u32, title: &str) -> Stream {
        Stream {
            language: Some(language.into()),
            channels: Some(channels),
            title: (!title.is_empty()).then(|| title.to_owned()),
            ..stream(index, StreamKind::Audio, codec)
        }
    }

    fn video(index: usize) -> Stream {
        Stream {
            width: Some(1920),
            height: Some(1080),
            ..stream(index, StreamKind::Video, "h264")
        }
    }

    fn file(streams: Vec<Stream>) -> MediaInfo {
        MediaInfo {
            container: "matroska".into(),
            container_description: "Matroska".into(),
            duration: 60.,
            streams,
            ..Default::default()
        }
    }

    fn a_release() -> MediaInfo {
        let mut forced = subtitle(4, Some("eng"), None);
        forced.flags.forced = true;
        file(vec![
            video(0),
            audio(1, "eac3", "tam", 6, "www.site.example"),
            audio(2, "aac", "tam", 2, ""),
            subtitle(3, Some("eng"), Some("English")),
            forced,
            subtitle(5, Some("fre"), None),
            subtitle(6, Some("spa"), Some("Spanish")),
            subtitle(7, None, None),
        ])
    }

    #[test]
    fn only_english_subtitles_stay() {
        let options = Options {
            names: Names::Leave,
            subtitles: Subtitles::English,
            copies: Copies::Keep,
        };
        let plan = plan(&a_release(), &options);
        // French and Spanish go. English, forced English and the one that
        // does not say its language stay.
        assert_eq!(
            plan.removals,
            [(5, Why::OtherLanguage), (6, Why::OtherLanguage)]
        );
        assert!(plan.renames.is_empty());
        assert_eq!(plan.removal(5), Some(Why::OtherLanguage));
        assert_eq!(plan.removal(3), None);
    }

    #[test]
    fn nothing_is_proposed_with_every_rule_off() {
        let options = Options {
            names: Names::Leave,
            subtitles: Subtitles::KeepAll,
            copies: Copies::Keep,
        };
        assert_eq!(plan(&a_release(), &options), Plan::default());
    }

    #[test]
    fn flagged_names_are_marked_and_the_rest_are_on_offer() {
        let options = Options {
            subtitles: Subtitles::KeepAll,
            ..Options::default()
        };
        let plan = plan(&a_release(), &options);
        assert!(plan.removals.is_empty());
        let stamped = plan.rename(Target::Stream(1)).unwrap();
        assert_eq!(stamped.flagged, Some(Reason::WebAddress));
        assert_eq!(stamped.new.as_deref(), Some("5.1 E-AC-3"));
        // A track with no name can be given its standard one, unasked.
        let unnamed = plan.rename(Target::Stream(2)).unwrap();
        assert_eq!(unnamed.flagged, None);
        assert_eq!(unnamed.current, None);
        assert_eq!(unnamed.new.as_deref(), Some("Stereo AAC"));
        // A name that already is the standard one is not listed.
        assert_eq!(plan.rename(Target::Stream(3)), None);
        // Nothing to call a subtitle that does not say its language.
        assert_eq!(plan.rename(Target::Stream(7)), None);
    }

    #[test]
    fn removing_names_only_lists_streams_that_have_one() {
        let options = Options {
            names: Names::Remove,
            subtitles: Subtitles::KeepAll,
            ..Options::default()
        };
        let plan = plan(&a_release(), &options);
        let targets: Vec<Target> = plan.renames.iter().map(|rename| rename.target).collect();
        assert_eq!(
            targets,
            [Target::Stream(1), Target::Stream(3), Target::Stream(6)]
        );
        assert!(plan.renames.iter().all(|rename| rename.new.is_none()));
    }

    #[test]
    fn lower_quality_copies_go_when_asked() {
        let options = Options {
            names: Names::Leave,
            subtitles: Subtitles::English,
            copies: Copies::RemoveLower,
        };
        let plan = plan(&a_release(), &options);
        assert_eq!(
            plan.removals,
            [
                (2, Why::LowerQuality),
                (5, Why::OtherLanguage),
                (6, Why::OtherLanguage)
            ]
        );
    }

    #[test]
    fn a_name_on_a_removed_stream_is_not_written() {
        let plan = plan(
            &a_release(),
            &Options {
                names: Names::Remove,
                ..Options::default()
            },
        );
        let edits = edits(&plan.renames, vec![6]);
        assert_eq!(edits.remove, [6]);
        assert_eq!(edits.titles.len(), 2);
        assert!(!edits.titles.contains_key(&6));
        assert_eq!(names_written(&edits), 2);
        assert!(super::edits([], Vec::new()).is_empty());
    }

    #[test]
    fn a_file_can_be_named_after_its_title() {
        let titled = |title: &str| MediaInfo {
            tags: vec![("TITLE".to_owned(), title.to_owned())],
            ..file(Vec::new())
        };
        let path = Path::new("/Movies/anjaan.2014.mkv");
        let name = |title: &str| name_from_title(&titled(title), path);
        assert_eq!(name("Anjaan (2014)").as_deref(), Some("Anjaan (2014).mkv"));
        // Release tags go, as they do from a file name.
        assert_eq!(
            name("Anjaan.2014.1080p.BluRay.x264").as_deref(),
            Some("Anjaan (2014).mkv")
        );
        // A title with nothing to cut stays whole; a slash or colon can't.
        assert_eq!(
            name("Kill Bill: Vol. 1").as_deref(),
            Some("Kill Bill- Vol. 1.mkv")
        );
        // A site's stamp is not a name, and a name already right is not offered.
        assert_eq!(name("Anjaan - www.site.example"), None);
        assert_eq!(name("Anjaan (2014) www.site.com"), None);
        assert_eq!(name("  "), None);
        assert_eq!(
            name_from_title(&titled("Anjaan (2014)"), Path::new("/M/Anjaan (2014).mkv")),
            None
        );
        assert_eq!(name_from_title(&file(Vec::new()), path), None);
    }

    #[test]
    fn counts_and_descriptions() {
        let mut cover = stream(8, StreamKind::Video, "png");
        cover.flags.attached_picture = true;
        let mut info = a_release();
        info.streams.push(cover);
        info.streams.push(stream(9, StreamKind::Attachment, "ttf"));
        let counts = Counts::of(&info);
        assert_eq!(
            counts,
            Counts {
                video: 2,
                audio: 2,
                subtitle: 5,
                other: 1
            }
        );
        assert_eq!(counts.total(), 10);
        assert_eq!(
            describe(&info, StreamKind::Video),
            ["1080p H.264", "Cover art"]
        );
        assert_eq!(
            describe(&info, StreamKind::Audio),
            ["5.1 E-AC-3 Tamil", "Stereo AAC Tamil"]
        );
        assert_eq!(
            describe(&info, StreamKind::Subtitle),
            ["English", "English Forced", "French", "Spanish", "SRT"]
        );
    }

    #[test]
    fn a_path_names_its_film_and_year() {
        let at = |path: &str| film(Path::new(path));
        let anjaan = at("/Movies/2014/Anjaan (2014)/Anjaan (2014) [tmdbid-278258].mkv");
        assert_eq!(anjaan.title, "Anjaan");
        assert_eq!(anjaan.year, Some(2014));
        // The year in the name wins over the folders: this film is from 2009.
        let film_2012 = at("/Movies/2012/2012 (2009).mkv");
        assert_eq!(
            (film_2012.title.as_str(), film_2012.year),
            ("2012", Some(2009))
        );
        // No year in the name: the film's folder, then a folder of the year.
        assert_eq!(at("/Movies/1999/Kill (2023)/kill.mkv").year, Some(2023));
        assert_eq!(at("/Movies/1999/Padayappa/padayappa.mkv").year, Some(1999));
        let plain = at("/Clips/holiday.mp4");
        assert_eq!((plain.title.as_str(), plain.year), ("holiday", None));
        assert_eq!(at("/TV/Show.S01E02.1080p.mkv").title, "Show S01E02");
    }
}
