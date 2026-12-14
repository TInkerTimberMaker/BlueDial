//! Browsing the whole library: the categories, lists of genres and other tags,
//! and long lists of artists, albums and tracks.
//!
//! The lists can be very long (tens of thousands of tracks), so the screen only
//! builds the rows in view and tells this worker which ones those are. Artwork,
//! and for tracks the rows themselves, are fetched for that window alone.

use std::collections::{HashSet, VecDeque};
use std::sync::mpsc::Receiver;

use slint::{Image, Model, ModelRc, VecModel, Weak};

use crate::plexamp::{encode, Client, Config, Entry};
type Error = Box<dyn std::error::Error + Send + Sync>;
use crate::{decode, track_row, AppWindow, Letter, LibCategory, SearchRow, Tile, TrackRow};

pub enum Request {
    /// The list of categories, with a count beside each.
    Root,
    Category(String),
    /// One entry of a tag list: "<kind>|<server path>", and for a folder
    /// "folder|<server path>|<name>". `scroll` is how far the list it was
    /// tapped in had been scrolled, to return there later.
    Tag { target: String, scroll: f32 },
    /// Back out of a folder to the one that holds it.
    FolderBack,
    /// Look for artists, albums and tracks matching these words.
    Search(String),
    /// The rows now in view: the first one and how many.
    Window { first: usize, count: usize },
}

/// Artwork is fetched at about the size it is shown, and only the most
/// recently seen pictures are kept, so memory stays flat however far a list is scrolled.
const ART_SIZE: u32 = 180;
const ART_KEPT: usize = 240;
const TRACK_PAGE: usize = 100;

/// (id, name, noun for the count, leads to a list of tags rather than to items)
const CATEGORIES: &[(&str, &str, &str, bool)] = &[
    ("artists", "Artists", "artist", false),
    ("albums", "Albums", "album", false),
    ("tracks", "Tracks", "track", false),
    ("playlists", "Playlists", "playlist", true),
    ("compilations", "Compilations", "compilation", false),
    ("soundtracks", "Soundtracks", "soundtrack", false),
    ("artist-genres", "Artist Genres", "genre", true),
    ("album-genres", "Album Genres", "genre", true),
    ("styles", "Styles", "style", true),
    ("moods", "Moods", "mood", true),
    ("labels", "Record Labels", "label", true),
    ("folders", "Folders", "folder", true),
];

/// Albums are listed as Plexamp lists them: by artist, each artist's oldest first.
const ALBUM_ORDER: &str = "sort=artist.titleSort,album.year";

/// What the long list on screen is, and what has been fetched for it so far.
enum Listing {
    None,
    Grid {
        generation: i32,
        thumbs: Vec<Option<String>>,
        loaded: HashSet<usize>,
        /// Rows with a picture, least recently seen first.
        order: VecDeque<usize>,
    },
    Tracks {
        generation: i32,
        path: String,
        total: usize,
        pages: HashSet<usize>,
    },
}

pub fn worker(config: Config, inbox: Receiver<Request>, ui: Weak<AppWindow>) {
    let mut client = Client::new(config);
    let mut listing = Listing::None;
    let mut generation = 0;
    let mut waiting: VecDeque<Request> = VecDeque::new();
    // The folders opened on the way to the one on screen, outermost first.
    let mut trail: Vec<Folder> = Vec::new();
    loop {
        let request = match waiting.pop_front() {
            Some(request) => request,
            None => match inbox.recv() {
                Ok(request) => request,
                Err(_) => return,
            },
        };
        waiting.extend(inbox.try_iter());
        // Of several scroll positions waiting, only the last still matters.
        if matches!(request, Request::Window { .. }) && waiting.iter().any(|later| matches!(later, Request::Window { .. })) {
            continue;
        }
        // The same goes for searches: each keystroke asks again.
        if matches!(request, Request::Search(_)) && waiting.iter().any(|later| matches!(later, Request::Search(_))) {
            continue;
        }
        match request {
            Request::Root => show_root(&mut client, &ui),
            Request::Search(query) => search(&mut client, &ui, &query, &inbox, &mut waiting),
            Request::Category(id) if id == "folders" => {
                trail.clear();
                let top = client.library_path().map(|library| Folder {
                    path: format!("{library}/folder"),
                    title: "Folders".to_string(),
                    scroll: 0.0,
                });
                match top.and_then(|top| show_folders(&mut client, &ui, &top, 0).map(|_| top)) {
                    Ok(top) => trail.push(top),
                    Err(error) => {
                        tags_failed(&ui, &error);
                        drop(failed(&ui, &id, error))
                    }
                }
            }
            Request::Category(id) => {
                generation += 1;
                listing = match open_category(&mut client, &ui, &id, generation) {
                    Ok(listing) => listing,
                    Err(error) => {
                        tags_failed(&ui, &error);
                        failed(&ui, &id, error)
                    }
                };
            }
            Request::Tag { target, scroll } if target.starts_with("folder") => {
                generation += 1;
                match open_folder(&mut client, &ui, &target, trail.len(), generation) {
                    Ok(Opened::Tracks(tracks)) => listing = tracks,
                    Ok(Opened::Folders(folder)) => {
                        if let Some(parent) = trail.last_mut() {
                            parent.scroll = scroll;
                        }
                        trail.push(folder);
                    }
                    Err(error) => eprintln!("folder {target} not loaded: {error}"),
                }
            }
            Request::Tag { target, .. } => {
                generation += 1;
                listing = match open_target(&mut client, &ui, &target, generation) {
                    Ok(listing) => listing,
                    Err(error) => failed(&ui, &target, error),
                };
            }
            Request::FolderBack => {
                if trail.len() > 1 {
                    let left = trail.pop();
                    let parent = trail.last().cloned().unwrap_or_default();
                    if let Err(error) = show_folders(&mut client, &ui, &parent, trail.len() - 1) {
                        eprintln!("folder {} not loaded: {error}", parent.path);
                        trail.extend(left);
                    }
                }
            }
            Request::Window { first, count } => fill(&mut client, &ui, &mut listing, first, count, &inbox, &mut waiting),
        }
    }
}

/// A category's list could not be had: Blue Dial Studio says why, and offers to ask again.
fn tags_failed(ui: &Weak<AppWindow>, error: &Error) {
    let reason = reason(&error.to_string());
    let _ = ui.upgrade_in_event_loop(move |ui| {
        ui.set_lib_tags_reason(reason.into());
        ui.set_lib_tags_state(2);
    });
}

/// An error as a few lines on the screen can show it: on one line, and not too long.
fn reason(error: &str) -> String {
    let line = error.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= 200 {
        return line;
    }
    let kept: String = line.chars().take(199).collect();
    format!("{}…", kept.trim_end())
}

fn failed(ui: &Weak<AppWindow>, what: &str, error: Error) -> Listing {
    eprintln!("library list {what} not loaded: {error}");
    let _ = ui.upgrade_in_event_loop(|ui| {
        ui.set_lib_status("Couldn't load this list".into());
        ui.set_lib_tags_status("Couldn't load this list".into());
    });
    Listing::None
}

/// 27764 -> "27,764"
fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (place, digit) in digits.chars().enumerate() {
        if place > 0 && (digits.len() - place) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn counted(number: usize, noun: &str) -> String {
    format!("{} {noun}{}", grouped(number), if number == 1 { "" } else { "s" })
}

/// Where a category's tags are listed, and the filter one of them applies: (list path, kind, filter name).
fn tag_source(library: &str, id: &str) -> Option<(String, &'static str, &'static str)> {
    Some(match id {
        "artist-genres" => (format!("{library}/genre?type=8"), "artists", "genre"),
        "album-genres" => (format!("{library}/genre?type=9"), "albums", "genre"),
        "styles" => (format!("{library}/style?type=9"), "albums", "style"),
        "moods" => (format!("{library}/mood?type=9"), "albums", "mood"),
        "labels" => (format!("{library}/studio?type=9"), "albums", "studio"),
        _ => return None,
    })
}

/// The items a category leads straight to: "<kind>|<server path>".
fn item_target(library: &str, id: &str) -> Option<String> {
    Some(match id {
        "artists" => format!("artists|{library}/all?type=8"),
        "albums" => format!("albums|{library}/all?type=9&{ALBUM_ORDER}"),
        "tracks" => format!("tracks|{library}/all?type=10&sort=titleSort"),
        // Albums credited to no one artist, as Plexamp counts them.
        "compilations" => format!("titled-albums|{library}/all?type=9&artist.title=Various%20Artists&sort=titleSort"),
        "soundtracks" => format!("titled-albums|{library}/all?type=9&album.subformat=Soundtrack&sort=titleSort"),
        _ => return None,
    })
}

fn show_root(client: &mut Client, ui: &Weak<AppWindow>) {
    let library = match client.library_path() {
        Ok(library) => library,
        Err(error) => {
            eprintln!("library not loaded: {error}");
            let _ = ui.upgrade_in_event_loop(|ui| ui.set_lib_root_status("Couldn't reach your library".into()));
            return;
        }
    };
    let rows: Vec<(String, String, String, bool)> = CATEGORIES
        .iter()
        .map(|(id, name, noun, tags)| {
            let count = if *id == "playlists" {
                client.playlists().map(|found| found.len())
            } else if *id == "folders" {
                client.count(&format!("{library}/folder"))
            } else if let Some((path, _, _)) = tag_source(&library, id) {
                client.tags(&path).map(|found| found.len())
            } else {
                let target = item_target(&library, id).unwrap_or_default();
                client.count(target.split_once('|').map_or("", |(_, path)| path))
            };
            let detail = count.map(|count| counted(count, noun)).unwrap_or_default();
            (id.to_string(), name.to_string(), detail, *tags)
        })
        .collect();
    let _ = ui.upgrade_in_event_loop(move |ui| {
        let rows: Vec<LibCategory> = rows
            .into_iter()
            .map(|(id, title, detail, tags)| LibCategory { id: id.into(), title: title.into(), detail: detail.into(), tags })
            .collect();
        ui.set_lib_cats(ModelRc::new(VecModel::from(rows)));
        ui.set_lib_root_status("".into());
    });
}

/// The letter a name is filed under: its first letter ignoring a leading
/// article, or "#" for digits and symbols.
fn initial(name: &str) -> char {
    let lower = name.trim().to_lowercase();
    let filed = ["the ", "a ", "an "].iter().find_map(|article| lower.strip_prefix(article)).unwrap_or(&lower);
    match filed.chars().find(|c| c.is_alphanumeric()) {
        Some(c) if c.is_ascii_alphabetic() => c.to_ascii_uppercase(),
        _ => '#',
    }
}

/// For a list in name order: each letter and the row where it starts.
/// Short lists get none; there is nothing to jump over.
fn letters<'a>(names: impl Iterator<Item = &'a str>) -> Vec<(String, usize)> {
    let mut found: Vec<(String, usize)> = Vec::new();
    let mut rows = 0;
    for (row, name) in names.enumerate() {
        rows += 1;
        let letter = initial(name).to_string();
        if !found.iter().any(|(seen, _)| *seen == letter) {
            found.push((letter, row));
        }
    }
    if rows < 40 || found.len() < 4 {
        found.clear();
    }
    found
}

fn letter_model(letters: Vec<(String, usize)>) -> ModelRc<Letter> {
    let rows: Vec<Letter> = letters.into_iter().map(|(label, row)| Letter { label: label.into(), row: row as i32 }).collect();
    ModelRc::new(VecModel::from(rows))
}

fn open_category(
    client: &mut Client,
    ui: &Weak<AppWindow>,
    id: &str,
    generation: i32,
) -> Result<Listing, Error> {
    let library = client.library_path()?;
    if let Some(target) = item_target(&library, id) {
        return open_target(client, ui, &target, generation);
    }
    // (name, detail, what tapping it opens)
    let tags: Vec<(String, String, String)> = if id == "playlists" {
        client
            .playlists()?
            .into_iter()
            .map(|(title, count, path)| (title, counted(count, "track"), format!("tracks|{path}")))
            .collect()
    } else {
        let (path, kind, filter) = tag_source(&library, id).ok_or("unknown category")?;
        let order = if kind == "albums" { format!("&{ALBUM_ORDER}") } else { String::new() };
        let kind_type = if kind == "albums" { 9 } else { 8 };
        client
            .tags(&path)?
            .into_iter()
            .map(|(title, key)| {
                // Labels are matched by name, the rest by the tag's id.
                let value = if filter == "studio" { encode(&title) } else { key };
                let target = format!("{kind}|{library}/all?type={kind_type}&{filter}={value}{order}");
                (title, String::new(), target)
            })
            .collect()
    };
    let index = if id == "playlists" { Vec::new() } else { letters(tags.iter().map(|(title, _, _)| title.as_str())) };
    let _ = ui.upgrade_in_event_loop(move |ui| {
        let rows: Vec<Tile> = tags
            .into_iter()
            .map(|(title, subtitle, target)| Tile {
                title: title.into(),
                subtitle: subtitle.into(),
                target: target.into(),
                ..Tile::default()
            })
            .collect();
        ui.set_lib_tags_status(if rows.is_empty() { "Nothing here".into() } else { "".into() });
        ui.set_lib_tags_state(1);
        ui.set_lib_tags(ModelRc::new(VecModel::from(rows)));
        ui.set_lib_tag_letters(letter_model(index));
        ui.set_lib_folders(false);
    });
    Ok(Listing::None)
}

/// Search results are shown with small pictures, and at most this many of each kind.
const SEARCH_ART_SIZE: u32 = 104;
const SEARCH_LIMIT: usize = 10;

/// Show what the library holds matching `query`, then fetch the pictures.
/// Gives up on the pictures as soon as another request arrives.
fn search(client: &mut Client, ui: &Weak<AppWindow>, query: &str, inbox: &Receiver<Request>, waiting: &mut VecDeque<Request>) {
    let query = query.trim().to_string();
    if query.is_empty() {
        let _ = ui.upgrade_in_event_loop(|ui| {
            ui.set_search_rows(ModelRc::default());
            ui.set_search_for("".into());
            ui.set_search_status("".into());
        });
        return;
    }
    let found = match client.search(&query, SEARCH_LIMIT) {
        Ok(found) => found,
        Err(error) => {
            eprintln!("search failed: {error}");
            let _ = ui.upgrade_in_event_loop(|ui| ui.set_search_status("Couldn't search the library".into()));
            return;
        }
    };
    let thumbs: Vec<Option<String>> = found.iter().map(|item| item.thumb.clone()).collect();
    let asked = query.clone();
    let _ = ui.upgrade_in_event_loop(move |ui| {
        // The words have changed since this was asked.
        if ui.get_search_text().trim() != asked {
            return;
        }
        let rows: Vec<SearchRow> = found
            .into_iter()
            .map(|item| SearchRow {
                kind: item.kind as i32,
                subtitle: match item.kind {
                    0 => format!("Artist  ·  {}", counted(item.albums, "album")),
                    1 => format!("Album  ·  {}", item.owner),
                    _ => format!("Song  ·  {}", item.owner),
                }
                .into(),
                title: item.title.into(),
                owner: item.owner.into(),
                // An artist is opened by id, an album or track by its server path.
                target: if item.kind == 0 { item.key.into() } else { format!("/library/metadata/{}", item.key).into() },
                track: item.track.map(track_row).unwrap_or_default(),
                ..SearchRow::default()
            })
            .collect();
        ui.set_search_status(if rows.is_empty() { "Nothing found".into() } else { "".into() });
        ui.set_search_rows(ModelRc::new(VecModel::from(rows)));
        ui.set_search_for(asked.into());
    });
    for (row, thumb) in thumbs.into_iter().enumerate() {
        let Some(thumb) = thumb else { continue };
        let moved_on: Vec<Request> = inbox.try_iter().collect();
        if !moved_on.is_empty() {
            waiting.extend(moved_on);
            return;
        }
        let Ok(artwork) = client.artwork(&thumb, SEARCH_ART_SIZE) else { continue };
        let (pixels, asked) = (decode(artwork), query.clone());
        let _ = ui.upgrade_in_event_loop(move |ui| {
            if ui.get_search_for() != asked {
                return;
            }
            let rows = ui.get_search_rows();
            if let Some(mut found) = rows.row_data(row) {
                found.image = Image::from_rgba8(pixels);
                found.has_image = true;
                rows.set_row_data(row, found);
            }
        });
    }
}

/// A folder whose sub-folders are, or were, on screen.
#[derive(Clone, Default)]
struct Folder {
    path: String,
    title: String,
    /// How far its list was scrolled when a sub-folder was opened.
    scroll: f32,
}

enum Opened {
    Folders(Folder),
    Tracks(Listing),
}

/// How a folder name is filed: digits and symbols first, then by letter, ignoring a leading article.
fn filed(name: &str) -> (bool, String) {
    let lower = name.trim().to_lowercase();
    let rest = ["the ", "a ", "an "].iter().find_map(|article| lower.strip_prefix(article)).unwrap_or(&lower);
    let rest: String = rest.chars().skip_while(|c| !c.is_alphanumeric()).collect();
    (initial(name) != '#', rest)
}

fn folder_tiles(folders: Vec<(String, String)>) -> Vec<(String, String, String)> {
    let mut folders = folders;
    folders.sort_by_cached_key(|(title, _)| filed(title));
    folders.into_iter().map(|(title, path)| (title.clone(), String::new(), format!("folder|{path}|{title}"))).collect()
}

/// List a folder's sub-folders. Tracks lying beside them get an entry of their own at the top.
fn show_folders(client: &mut Client, ui: &Weak<AppWindow>, folder: &Folder, depth: usize) -> Result<(), Error> {
    let (folders, tracks) = client.folder(&folder.path)?;
    show_folder_list(ui, folder, depth, folders, tracks.len());
    Ok(())
}

fn show_folder_list(ui: &Weak<AppWindow>, folder: &Folder, depth: usize, folders: Vec<(String, String)>, loose: usize) {
    let index = letters(folder_tiles(folders.clone()).iter().map(|(title, _, _)| title.as_str()));
    let mut tiles = folder_tiles(folders);
    // The index counts rows from the first folder.
    let index = if loose > 0 { Vec::new() } else { index };
    if loose > 0 {
        tiles.insert(0, ("Tracks in this folder".to_string(), counted(loose, "track"), format!("folder-tracks|{}|{}", folder.path, folder.title)));
    }
    let folder = folder.clone();
    let _ = ui.upgrade_in_event_loop(move |ui| {
        // The list was left while this one was on its way.
        if ui.get_lib_level() == 0 {
            return;
        }
        let rows: Vec<Tile> = tiles
            .into_iter()
            .map(|(title, subtitle, target)| Tile { title: title.into(), subtitle: subtitle.into(), target: target.into(), ..Tile::default() })
            .collect();
        ui.set_lib_tags_status(if rows.is_empty() { "Nothing here".into() } else { "".into() });
        ui.set_lib_tags_state(1);
        ui.set_lib_tags_title(folder.title.into());
        ui.set_lib_tags(ModelRc::new(VecModel::from(rows)));
        ui.set_lib_tag_letters(letter_model(index));
        ui.set_lib_folders(true);
        ui.set_lib_folder_depth(depth as i32);
        ui.set_lib_tags_scroll(folder.scroll);
        ui.set_lib_level(1);
    });
}

/// Open a folder tapped in a list of folders: its sub-folders if it has any, otherwise its tracks.
fn open_folder(client: &mut Client, ui: &Weak<AppWindow>, target: &str, depth: usize, generation: i32) -> Result<Opened, Error> {
    let mut parts = target.splitn(3, '|');
    let (kind, path, title) = (parts.next().unwrap_or(""), parts.next().ok_or("malformed folder")?, parts.next().unwrap_or(""));
    let (folders, tracks) = client.folder(path)?;
    if kind == "folder" && !folders.is_empty() {
        let folder = Folder { path: path.to_string(), title: title.to_string(), scroll: 0.0 };
        show_folder_list(ui, &folder, depth, folders, tracks.len());
        return Ok(Opened::Folders(folder));
    }
    // A play queue made from the folder would take in its sub-folders too.
    let play_path = if folders.is_empty() { path.to_string() } else { String::new() };
    let (total, title) = (tracks.len(), title.to_string());
    let _ = ui.upgrade_in_event_loop(move |ui| {
        if ui.get_lib_level() == 0 {
            return;
        }
        let rows: Vec<TrackRow> = tracks.into_iter().map(track_row).collect();
        ui.set_lib_title(title.into());
        ui.set_lib_kind(2);
        ui.set_lib_tracks(ModelRc::new(VecModel::from(rows)));
        ui.set_lib_items(ModelRc::default());
        ui.set_lib_total(total as i32);
        ui.set_lib_count(counted(total, "track").into());
        ui.set_lib_letters(ModelRc::default());
        ui.set_lib_play_path(play_path.into());
        ui.set_lib_status(if total == 0 { "Nothing here".into() } else { "".into() });
        ui.set_lib_from_tags(true);
        ui.set_lib_scroll(0.0);
        ui.set_lib_generation(generation);
        ui.set_lib_level(2);
    });
    // Every row is already here, so there are no pages left to fetch.
    Ok(Opened::Tracks(Listing::None))
}

/// Show a list of artists, albums or tracks.
fn open_target(
    client: &mut Client,
    ui: &Weak<AppWindow>,
    target: &str,
    generation: i32,
) -> Result<Listing, Error> {
    let (kind, path) = target.split_once('|').ok_or("malformed list target")?;
    if kind == "tracks" {
        return open_tracks(client, ui, path, generation);
    }
    let artists = kind == "artists";
    let entries: Vec<Entry> = client.entries(path)?;
    let index = letters(entries.iter().map(|entry| match kind {
        "albums" => entry.owner.as_str(),
        _ => entry.sort.as_str(),
    }));
    let thumbs: Vec<Option<String>> = entries.iter().map(|entry| entry.thumb.clone()).collect();
    let _ = ui.upgrade_in_event_loop(move |ui| {
        let total = entries.len();
        let rows: Vec<Tile> = entries
            .into_iter()
            .map(|entry| Tile {
                title: entry.title.into(),
                subtitle: if artists { entry.detail.into() } else { entry.owner.into() },
                // An artist is opened by id, an album by its server path.
                target: if artists { entry.key.into() } else { format!("/library/metadata/{}", entry.key).into() },
                ..Tile::default()
            })
            .collect();
        ui.set_lib_kind(if artists { 0 } else { 1 });
        ui.set_lib_items(ModelRc::new(VecModel::from(rows)));
        ui.set_lib_tracks(ModelRc::default());
        ui.set_lib_total(total as i32);
        ui.set_lib_count(counted(total, if artists { "artist" } else { "album" }).into());
        ui.set_lib_letters(letter_model(index));
        ui.set_lib_play_path("".into());
        ui.set_lib_status(if total == 0 { "Nothing here".into() } else { "".into() });
        ui.set_lib_generation(generation);
    });
    Ok(Listing::Grid { generation, thumbs, loaded: HashSet::new(), order: VecDeque::new() })
}

fn open_tracks(
    client: &mut Client,
    ui: &Weak<AppWindow>,
    path: &str,
    generation: i32,
) -> Result<Listing, Error> {
    let (total, first) = client.track_page(path, 0, TRACK_PAGE)?;
    // The whole library's tracks are in name order, and the server knows how
    // many fall under each letter. A playlist is in its own order.
    let whole_library = path.contains("/all?type=10");
    let mut index: Vec<(String, usize)> = Vec::new();
    if whole_library {
        let mut row = 0;
        for (letter, count) in client.first_letters(&path.replace("/all?", "/firstCharacter?").replace("&sort=titleSort", "")).unwrap_or_default() {
            index.push((letter, row));
            row += count;
        }
    }
    let play_path = if whole_library { String::new() } else { path.to_string() };
    let _ = ui.upgrade_in_event_loop(move |ui| {
        let rows = VecModel::from(vec![TrackRow::default(); total]);
        for (row, track) in first.into_iter().enumerate().take(total) {
            rows.set_row_data(row, track_row(track));
        }
        ui.set_lib_kind(2);
        ui.set_lib_tracks(ModelRc::new(rows));
        ui.set_lib_items(ModelRc::default());
        ui.set_lib_total(total as i32);
        ui.set_lib_count(counted(total, "track").into());
        ui.set_lib_letters(letter_model(index));
        ui.set_lib_play_path(play_path.into());
        ui.set_lib_status(if total == 0 { "Nothing here".into() } else { "".into() });
        ui.set_lib_generation(generation);
    });
    Ok(Listing::Tracks { generation, path: path.to_string(), total, pages: HashSet::from([0]) })
}

/// Fetch what the rows in view still lack. Gives up as soon as another request
/// arrives: the view has moved on, or a different list was opened.
fn fill(
    client: &mut Client,
    ui: &Weak<AppWindow>,
    listing: &mut Listing,
    first: usize,
    count: usize,
    inbox: &Receiver<Request>,
    waiting: &mut VecDeque<Request>,
) {
    match listing {
        Listing::None => {}
        Listing::Tracks { generation, path, total, pages } => {
            let generation = *generation;
            let last = (first + count + 10).min(total.saturating_sub(1));
            for page in first.saturating_sub(10) / TRACK_PAGE..=last / TRACK_PAGE {
                if pages.contains(&page) {
                    continue;
                }
                match client.track_page(path, page * TRACK_PAGE, TRACK_PAGE) {
                    Ok((_, tracks)) => {
                        pages.insert(page);
                        let _ = ui.upgrade_in_event_loop(move |ui| {
                            if ui.get_lib_generation() != generation {
                                return;
                            }
                            let rows = ui.get_lib_tracks();
                            for (offset, track) in tracks.into_iter().enumerate() {
                                if page * TRACK_PAGE + offset < rows.row_count() {
                                    rows.set_row_data(page * TRACK_PAGE + offset, track_row(track));
                                }
                            }
                        });
                    }
                    Err(error) => eprintln!("tracks from {} not loaded: {error}", page * TRACK_PAGE),
                }
            }
        }
        Listing::Grid { generation, thumbs, loaded, order } => {
            let generation = *generation;
            let window = first..(first + count).min(thumbs.len());
            // Pictures in view are the last to be let go.
            order.retain(|row| !window.contains(row));
            order.extend(window.clone().filter(|row| loaded.contains(row)));
            for row in window {
                if loaded.contains(&row) {
                    continue;
                }
                let moved_on: Vec<Request> = inbox.try_iter().collect();
                if !moved_on.is_empty() {
                    waiting.extend(moved_on);
                    return;
                }
                loaded.insert(row);
                let Some(thumb) = &thumbs[row] else { continue };
                let pixels = match client.artwork(thumb, ART_SIZE) {
                    Ok(artwork) => decode(artwork),
                    Err(error) => {
                        eprintln!("library artwork not loaded: {error}");
                        continue;
                    }
                };
                order.push_back(row);
                let dropped = if order.len() > ART_KEPT { order.pop_front() } else { None };
                if let Some(dropped) = dropped {
                    loaded.remove(&dropped);
                }
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    if ui.get_lib_generation() != generation {
                        return;
                    }
                    let tiles = ui.get_lib_items();
                    if let Some(mut tile) = tiles.row_data(row) {
                        tile.image = Image::from_rgba8(pixels);
                        tile.has_image = true;
                        tiles.set_row_data(row, tile);
                    }
                    if let Some(mut tile) = dropped.and_then(|dropped| Some((dropped, tiles.row_data(dropped)?))) {
                        tile.1.image = Image::default();
                        tile.1.has_image = false;
                        tiles.set_row_data(tile.0, tile.1);
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_is_one_line_of_no_great_length() {
        assert_eq!(reason("connection refused\n  (os error 61)"), "connection refused (os error 61)");
        let long = reason(&"word ".repeat(100));
        assert_eq!(long.chars().count(), 200);
        assert!(long.ends_with("word…"));
    }

    #[test]
    fn files_names_under_letters() {
        assert_eq!(initial("The Beatles"), 'B');
        assert_eq!(initial("2Pac"), '#');
        assert_eq!(initial("“Weird Al” Yankovic"), 'W');
        assert_eq!(initial("a-ha"), 'A');
        assert_eq!(initial(""), '#');
    }

    #[test]
    fn finds_where_each_letter_starts() {
        let names: Vec<String> = (0..60).map(|i| format!("{}name", ["1", "A", "A", "B", "C", "D"][i / 10])).collect();
        let found = letters(names.iter().map(String::as_str));
        assert_eq!(found, vec![("#".into(), 0), ("A".into(), 10), ("B".into(), 30), ("C".into(), 40), ("D".into(), 50)]);
        assert!(letters(["Abba", "Beck"].into_iter()).is_empty());
    }

    #[test]
    fn files_folders_in_name_order() {
        let folders = ["The Beatles", "“Weird Al” Yankovic", "2Pac", "ABBA", "10,000 Maniacs"]
            .map(|name| (name.to_string(), format!("/f?parent={name}")));
        let tiles = folder_tiles(folders.to_vec());
        let names: Vec<&str> = tiles.iter().map(|(title, _, _)| title.as_str()).collect();
        assert_eq!(names, ["10,000 Maniacs", "2Pac", "ABBA", "The Beatles", "“Weird Al” Yankovic"]);
        assert_eq!(tiles[3].2, "folder|/f?parent=The Beatles|The Beatles");
    }

    #[test]
    fn groups_thousands() {
        assert_eq!(counted(27764, "track"), "27,764 tracks");
        assert_eq!(counted(1, "album"), "1 album");
        assert_eq!(grouped(1000000), "1,000,000");
    }
}
