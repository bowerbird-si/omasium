//! Import the one user-selected bookmark file. Never scan browser profiles.
use crate::{
    NetscapeParseOptions, ParsedNetscapeBookmarks, escape_html_attr, escape_html_text,
    parse_netscape_html,
};
use omasium_core::UlidGenerator;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::{fs, io::Read};

const HEADER: &str = "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n<TITLE>Bookmarks</TITLE>\n<DL><p>\n";
const END: &str = "</DL><p>\n";
const MAX_FILE: u64 = 32 * 1024 * 1024;

fn link(html: &mut String, title: &str, url: &str) {
    html.push_str(&format!(
        "<DT><A HREF=\"{}\">{}</A>\n",
        escape_html_attr(url),
        escape_html_text(title)
    ));
}

fn folder(html: &mut String, title: &str) {
    html.push_str(&format!(
        "<DT><H3>{}</H3>\n<DL><p>\n",
        escape_html_text(title)
    ));
}

fn chromium(input: &str) -> Result<String, String> {
    fn append(node: &Value, html: &mut String) -> Result<(), String> {
        let title = node["name"].as_str().unwrap_or_default();
        if let Some(children) = node["children"].as_array() {
            folder(html, title);
            for item in children {
                append(item, html)?;
            }
            html.push_str(END);
        } else if let Some(url) = node["url"].as_str() {
            link(html, title, url);
        } else {
            return Err("Expected a bookmark or folder".into());
        }
        Ok(())
    }
    let tree: Value = serde_json::from_str(input).map_err(|e| e.to_string())?;
    let roots = tree["roots"]
        .as_object()
        .ok_or("Missing browser bookmark roots")?;
    let mut html = HEADER.to_owned();
    for root in roots.values() {
        append(root, &mut html)?;
    }
    html.push_str(END);
    Ok(html)
}

fn firefox(source: &Path) -> Result<String, Box<dyn std::error::Error>> {
    // SQLite may need sidecar writes even for a read-only connection in WAL
    // mode. Only open a private copy and include the committed WAL frames.
    fn files(source: &Path) -> std::io::Result<Vec<(PathBuf, u64, std::time::SystemTime)>> {
        let mut paths = vec![source.to_owned()];
        let mut wal = source.as_os_str().to_owned();
        wal.push("-wal");
        if Path::new(&wal).try_exists()? {
            paths.push(wal.into());
        }
        paths
            .into_iter()
            .map(|p| {
                let md = p.metadata()?;
                if !md.is_file() || md.len() > 1_073_741_824 {
                    return Err(std::io::Error::other(
                        "Choose a Firefox Places file up to 1 GiB",
                    ));
                }
                Ok((p, md.len(), md.modified()?))
            })
            .collect()
    }
    let work = tempfile::tempdir()?;
    let copy = work.path().join("places.sqlite");
    let before = files(source)?;
    for (index, (path, size, _)) in before.iter().enumerate() {
        let target = if index == 0 {
            copy.clone()
        } else {
            work.path().join("places.sqlite-wal")
        };
        if fs::copy(path, target)? != *size {
            return Err(
                "Firefox changed the file during import. Retry after closing Firefox".into(),
            );
        }
    }
    if before != files(source)? {
        return Err("Firefox changed the file during import. Retry after closing Firefox".into());
    }
    let db = Connection::open_with_flags(copy, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
    let mut statement = db.prepare(
        "SELECT b.id,b.parent,b.type,coalesce(b.title,''),coalesce(p.url,''),coalesce(b.guid,'')
        FROM moz_bookmarks b LEFT JOIN moz_places p ON p.id=b.fk WHERE b.type IN (1,2)
        ORDER BY b.parent,b.position,b.id LIMIT 100001",
    )?;
    struct Item {
        id: i64,
        folder: bool,
        title: String,
        url: String,
    }
    let mut children = BTreeMap::<i64, Vec<Item>>::new();
    let mut root = None;
    let mut rows = statement.query([])?;
    let mut size = 0;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        let parent: i64 = row.get(1)?;
        let item = Item {
            id: row.get(0)?,
            folder: row.get::<_, i64>(2)? == 2,
            title: row.get(3)?,
            url: row.get(4)?,
        };
        let guid: String = row.get(5)?;
        if guid == "root________" {
            root = Some(item.id);
            continue;
        }
        if guid == "tags________" {
            continue;
        }
        size += item.title.len() + item.url.len();
        count += 1;
        if count > 100_000 || size > MAX_FILE as usize {
            return Err("Bookmark list is too large".into());
        }
        children.entry(parent).or_default().push(item);
    }
    fn append(
        id: i64,
        tree: &BTreeMap<i64, Vec<Item>>,
        seen: &mut BTreeSet<i64>,
        depth: u32,
        html: &mut String,
    ) -> Result<(), String> {
        if depth > 64 || !seen.insert(id) {
            return Err("Invalid Firefox folder tree".into());
        }
        for item in tree.get(&id).into_iter().flatten() {
            if item.folder {
                folder(html, &item.title);
                append(item.id, tree, seen, depth + 1, html)?;
                html.push_str(END);
            } else {
                link(html, &item.title, &item.url);
            }
        }
        Ok(())
    }
    let mut html = HEADER.to_owned();
    append(
        root.ok_or("Missing Firefox bookmark root")?,
        &children,
        &mut BTreeSet::new(),
        0,
        &mut html,
    )?;
    html.push_str(END);
    Ok(html)
}

pub fn prepare(
    path: &Path,
    opts: &NetscapeParseOptions,
) -> Result<ParsedNetscapeBookmarks, String> {
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err("Select a regular bookmark file".into());
    }
    let html = if path.extension().is_some_and(|ext| ext == "sqlite") {
        firefox(path).map_err(|e| e.to_string())?
    } else {
        let mut data = String::new();
        file.take(MAX_FILE + 1)
            .read_to_string(&mut data)
            .map_err(|e| e.to_string())?;
        if data.len() > MAX_FILE as usize {
            return Err("Bookmark file exceeds 32 MiB".into());
        }
        if data.trim_start().starts_with('{') {
            chromium(&data)?
        } else {
            data
        }
    };
    parse_netscape_html(&html, opts, &mut UlidGenerator::independent()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium_core::{ProfileId, Ulid};
    #[test]
    fn imports_firefox_snapshot_with_wal_and_chromium_folders_without_touching_source() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("places.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE moz_places(id INTEGER PRIMARY KEY,url TEXT);
            CREATE TABLE moz_bookmarks(id INTEGER PRIMARY KEY,parent INTEGER,type INTEGER,position INTEGER,title TEXT,guid TEXT,fk INTEGER);
            INSERT INTO moz_places VALUES(1,'https://example.org/');
            INSERT INTO moz_bookmarks VALUES (1,0,2,0,'root','root________',NULL),(2,1,2,0,'Docs','folder',NULL),(3,2,1,0,'Rust & C','link',1);
        ").unwrap();
        let before = fs::read(&path).unwrap();
        let wal = fs::read(home.path().join("places.sqlite-wal")).unwrap();
        let opts = NetscapeParseOptions::new(ProfileId::from_ulid(Ulid::from_u128(1)), 100);
        let firefox = prepare(&path, &opts).unwrap();
        assert_eq!(firefox.saved_bookmarks.len(), 1);
        assert_eq!(fs::read(path).unwrap(), before);
        assert_eq!(
            fs::read(home.path().join("places.sqlite-wal")).unwrap(),
            wal
        );
        let path = home.path().join("Bookmarks");
        fs::write(&path,r#"{"roots":{"bookmark_bar":{"name":"Docs","children":[{"name":"Rust & C","url":"https://example.org/"}]}}}"#).unwrap();
        let chrome = prepare(&path, &opts).unwrap();
        assert_eq!(
            chrome.saved_bookmarks[0].title,
            firefox.saved_bookmarks[0].title
        );
        assert_eq!(chrome.saved_bookmarks[0].path_tag, "docs");
        fs::write(&path, "{bad").unwrap();
        assert!(prepare(&path, &opts).is_err());
    }
}
