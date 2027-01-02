// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Reads EPUBs: details, the cover, the table of contents, and how much text
//! there is before each file and heading.

use std::{
    collections::HashMap,
    io::{Read, Seek},
};

use anyhow::{Context, Result, bail};
use roxmltree::{Document as Xml, Node, ParsingOptions};
use zip::ZipArchive;

use crate::{
    details::{isbn, plain_text, year},
    html::{self, Piece, unescape},
    model::{Details, Document, Heading, Series, TextIndex},
};

/// The most of one file in an EPUB to read, so a small download can't unpack to
/// more than fits in memory.
const LARGEST_FILE: u64 = 64 * 1024 * 1024;
/// The most to read from all of them.
const LARGEST_BOOK: u64 = 512 * 1024 * 1024;
/// The largest package document or table of contents. These are parsed into trees.
const LARGEST_XML: usize = 8 * 1024 * 1024;
/// The most files to go through, and the most headings.
const MOST: usize = 20_000;
/// The most elements looked at for one piece of text, and the most of each kind.
const MOST_NODES: usize = 2_000;

pub struct Info {
    pub details: Details,
    pub index: TextIndex,
    pub has_cover: bool,
}

struct Epub<R> {
    zip: ZipArchive<R>,
    left: u64,
}

impl<R: Read + Seek> Epub<R> {
    fn open(file: R) -> Result<Epub<R>> {
        let zip = ZipArchive::new(file)?;
        Ok(Epub {
            zip,
            left: LARGEST_BOOK,
        })
    }

    fn bytes(&mut self, name: &str) -> Result<Vec<u8>> {
        let most = LARGEST_FILE.min(self.left);
        let file = self
            .zip
            .by_name(name)
            .with_context(|| format!("no {name}"))?;
        let mut bytes = Vec::new();
        file.take(most + 1).read_to_end(&mut bytes)?;
        let read = bytes.len() as u64;
        if read > most {
            bail!("{name} is too large");
        }
        self.left -= read;
        Ok(bytes)
    }

    fn text(&mut self, name: &str) -> Result<String> {
        let bytes = self.bytes(name)?;
        let utf16 = |from: fn([u8; 2]) -> u16| {
            let units = bytes[2..].as_chunks().0.iter().map(|b| from(*b));
            char::decode_utf16(units)
                .map(|c| c.unwrap_or('\u{fffd}'))
                .collect()
        };
        let text: String = match bytes.get(..2) {
            Some([0xfe, 0xff]) => utf16(u16::from_be_bytes),
            Some([0xff, 0xfe]) => utf16(u16::from_le_bytes),
            _ => String::from_utf8_lossy(&bytes).into_owned(),
        };
        Ok(text.trim_start_matches('\u{feff}').to_owned())
    }
}

/// XML, with the entities from HTML that books use without declaring them.
fn with_entities(text: &str) -> String {
    let known = [
        ("&nbsp;", "&#160;"),
        ("&mdash;", "—"),
        ("&ndash;", "–"),
        ("&hellip;", "…"),
        ("&lsquo;", "‘"),
        ("&rsquo;", "’"),
        ("&ldquo;", "“"),
        ("&rdquo;", "”"),
        ("&copy;", "©"),
        ("&shy;", ""),
    ];
    let mut text = text.to_owned();
    for (entity, character) in known {
        if text.contains(entity) {
            text = text.replace(entity, character);
        }
    }
    text
}

fn xml(text: &str) -> Result<Xml<'_>> {
    if text.len() > LARGEST_XML {
        bail!("its package or contents are too large");
    }
    let options = ParsingOptions {
        allow_dtd: true,
        nodes_limit: 1_000_000,
        ..ParsingOptions::default()
    };
    Ok(Xml::parse_with_options(text, options)?)
}

pub fn decode(href: &str) -> String {
    let bytes = href.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = bytes
            .get(at + 1..at + 3)
            .and_then(|h| std::str::from_utf8(h).ok());
        if bytes[at] == b'%'
            && let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            decoded.push(byte);
            at += 3;
        } else {
            decoded.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// The name in the archive of a link in the file `from`, and its fragment.
fn resolve(from: &str, href: &str) -> (String, Option<String>) {
    let (path, fragment) = match href.split_once('#') {
        Some((path, fragment)) => (path, Some(decode(fragment))),
        None => (href, None),
    };
    if path.is_empty() {
        return (from.to_owned(), fragment);
    }
    let mut parts: Vec<&str> = from.split('/').collect();
    parts.pop();
    let path = decode(path);
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    (parts.join("/"), fragment)
}

fn element<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    node.descendants().find(|n| n.tag_name().name() == name)
}

/// All the text in a node, with its spaces tidied.
fn text_of(node: Node) -> String {
    let all: String = node
        .descendants()
        .take(MOST_NODES)
        .filter(Node::is_text)
        .filter_map(|n| n.text())
        .collect();
    all.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Details from a package document, such as Calibre's `metadata.opf`.
pub fn from_opf(text: &str) -> Result<Details> {
    let text = with_entities(text);
    let package = xml(&text)?;
    Ok(package_details(&package))
}

fn package_details(package: &Xml) -> Details {
    let Some(metadata) = element(package.root(), "metadata") else {
        return Details::default();
    };
    let named = |name: &'static str| {
        let all = metadata
            .descendants()
            .filter(move |n| n.tag_name().name() == name)
            .take(MOST_NODES);
        all.map(|n| (n, text_of(n)))
            .filter(|(_, text)| !text.is_empty())
    };
    // EPUB 3 says more about an element in others that point back at it.
    let mut refinements: HashMap<(&str, &str), String> = HashMap::new();
    for (node, text) in named("meta") {
        if let Some(id) = node.attribute("refines").and_then(|r| r.strip_prefix('#'))
            && let Some(property) = node.attribute("property")
        {
            refinements.entry((id, property)).or_insert(text);
        }
    }
    let refined = |node: Node, property: &str| {
        let id = node.attribute("id")?;
        refinements.get(&(id, property)).cloned()
    };
    let attribute = |node: Node, name: &str| {
        let mut attributes = node.attributes();
        attributes
            .find(|a| a.name() == name)
            .map(|a| a.value().to_owned())
    };
    let old_meta = |name: &str| {
        let mut all = metadata
            .descendants()
            .filter(|n| n.attribute("name") == Some(name));
        all.find_map(|n| n.attribute("content")).map(str::to_owned)
    };

    let mut details = Details::default();
    for (node, text) in named("title") {
        if refined(node, "title-type").as_deref() == Some("subtitle") {
            details.subtitle = Some(text);
        } else if details.title.is_empty() {
            details.title = text;
        }
    }
    for (node, text) in named("creator").chain(named("contributor")) {
        let creator = node.tag_name().name() == "creator";
        let role = attribute(node, "role").or_else(|| refined(node, "role"));
        match role.as_deref() {
            Some("nrt") => details.narrators.push(text),
            Some("aut") => details.authors.push(text),
            None if creator => details.authors.push(text),
            _ => {}
        }
    }
    for (node, text) in named("identifier") {
        let scheme = attribute(node, "scheme").unwrap_or_default().to_lowercase();
        let is_isbn = scheme == "isbn" || text.to_lowercase().contains("isbn");
        if is_isbn && details.isbn.is_none() {
            details.isbn = isbn(&text);
        } else if matches!(scheme.as_str(), "amazon" | "mobi-asin" | "asin") {
            // An ebook's own, which Audible doesn't know: not kept.
        }
    }
    let first = |name| named(name).next().map(|(_, text)| text);
    // Not through text_of, which would join its paragraphs.
    details.description = metadata
        .descendants()
        .find(|n| n.tag_name().name() == "description")
        .and_then(|n| plain_text(n.text()?));
    details.publisher = first("publisher");
    details.language = first("language");
    details.year = first("date").and_then(|d| year(&d));
    details.genres = named("subject").map(|(_, text)| text).collect();
    if let Some(name) = old_meta("calibre:series") {
        let number = old_meta("calibre:series_index");
        let number = number.map(|n| n.trim_end_matches(".0").to_owned());
        details.series = vec![Series { name, number }];
    } else {
        let collections = named("meta")
            .filter(|(n, _)| n.attribute("property") == Some("belongs-to-collection"))
            .filter(|(n, _)| refined(*n, "collection-type").is_none_or(|t| t == "series"));
        details.series = collections
            .map(|(n, name)| Series {
                name,
                number: refined(n, "group-position"),
            })
            .collect();
    }
    details
}

struct Package {
    name: String,
    text: String,
}

fn package<R: Read + Seek>(epub: &mut Epub<R>) -> Result<Package> {
    let container = epub.text("META-INF/container.xml")?;
    let container = xml(&container)?;
    let name = element(container.root(), "rootfile")
        .and_then(|n| n.attribute("full-path"))
        .context("the container names no package")?
        .to_owned();
    let text = with_entities(&epub.text(&name)?);
    Ok(Package { name, text })
}

/// The name of the cover image in the archive.
fn cover_name(package: &Package, opf: &Xml) -> Option<String> {
    let items = || opf.descendants().filter(|n| n.tag_name().name() == "item");
    let is_image = |n: &Node| {
        n.attribute("media-type")
            .is_some_and(|m| m.starts_with("image/"))
    };
    let by_id = || {
        let mut metas = opf
            .descendants()
            .filter(|n| n.attribute("name") == Some("cover"));
        let id = metas.find_map(|n| n.attribute("content"))?;
        items().find(|n| n.attribute("id") == Some(id) && is_image(n))
    };
    let property = |n: &Node| {
        let properties = n.attribute("properties").unwrap_or_default();
        properties.split_whitespace().any(|p| p == "cover-image")
    };
    let guess = |n: &Node| {
        let id = n.attribute("id").unwrap_or_default().to_lowercase();
        is_image(n) && id.contains("cover")
    };
    let item = items()
        .find(property)
        .or_else(by_id)
        .or_else(|| items().find(guess))?;
    Some(resolve(&package.name, item.attribute("href")?).0)
}

/// Characters that aren't spaces, and how many come before each id.
#[derive(Default)]
struct Measure {
    length: u64,
    ids: HashMap<String, u64>,
}

impl Measure {
    fn text(&mut self, text: &str) {
        self.length += text.chars().filter(|c| !c.is_whitespace()).count() as u64;
    }

    fn id(&mut self, id: &str) {
        if !id.is_empty() {
            self.ids.entry(id.to_owned()).or_insert(self.length);
        }
    }
}

fn measure(text: &str) -> Measure {
    let mut measure = Measure::default();
    // The head has a title that isn't part of the text.
    let mut in_head = false;
    for piece in html::pieces(text) {
        match piece {
            Piece::Text(text) if !in_head => measure.text(&unescape(text)),
            Piece::Open(tag) => {
                in_head = match tag.name {
                    name if name.eq_ignore_ascii_case("head") => !tag.empty,
                    // Also when nobody closed the head.
                    name if name.eq_ignore_ascii_case("body") => false,
                    _ => in_head,
                };
                for (name, value) in tag.attributes() {
                    if !in_head && matches!(name, "id" | "name" | "ID" | "NAME") {
                        measure.id(&unescape(value));
                    }
                }
            }
            Piece::Close(name) if name.eq_ignore_ascii_case("head") => in_head = false,
            _ => {}
        }
    }
    measure
}

/// A title, how deep it is, and its link.
type Link = (String, usize, String);

/// An EPUB 3 navigation document.
fn from_nav(document: &Xml) -> Vec<Link> {
    fn list(node: Node, depth: usize, links: &mut Vec<Link>) {
        for item in node.children().filter(|n| n.tag_name().name() == "li") {
            for child in item.children() {
                match child.tag_name().name() {
                    "a" => {
                        let href = child.attribute("href").unwrap_or_default();
                        links.push((text_of(child), depth, href.to_owned()));
                    }
                    "ol" if depth < 16 => list(child, depth + 1, links),
                    _ => {}
                }
            }
        }
    }
    let mut navs = document
        .descendants()
        .filter(|n| n.tag_name().name() == "nav");
    let contents = navs.find(|n| {
        let mut attributes = n.attributes();
        attributes.any(|a| a.name() == "type" && a.value().split_whitespace().any(|t| t == "toc"))
    });
    let mut links = Vec::new();
    if let Some(ol) = contents.and_then(|n| element(n, "ol")) {
        list(ol, 0, &mut links);
    }
    links
}

/// An EPUB 2 NCX.
fn from_ncx(document: &Xml) -> Vec<Link> {
    let points = document
        .descendants()
        .filter(|n| n.tag_name().name() == "navPoint");
    points
        .filter_map(|point| {
            let child = |name| point.children().find(|n| n.tag_name().name() == name);
            let depth = point
                .ancestors()
                .skip(1)
                .filter(|n| n.tag_name().name() == "navPoint");
            let href = child("content")?.attribute("src")?;
            Some((text_of(child("navLabel")?), depth.count(), href.to_owned()))
        })
        .collect()
}

pub fn read(file: impl Read + Seek) -> Result<Info> {
    let mut epub = Epub::open(file)?;
    let package = package(&mut epub)?;
    let opf = xml(&package.text)?;
    let items: HashMap<&str, Node> = opf
        .descendants()
        .filter(|n| n.tag_name().name() == "item")
        .filter_map(|n| Some((n.attribute("id")?, n)))
        .collect();
    let spine = element(opf.root(), "spine").context("it has no spine")?;

    let mut index = TextIndex::default();
    let mut ids: HashMap<String, (u64, HashMap<String, u64>)> = HashMap::new();
    for reference in spine
        .children()
        .filter(|n| n.tag_name().name() == "itemref")
        .take(MOST)
    {
        let Some(href) = reference
            .attribute("idref")
            .and_then(|id| items.get(id)?.attribute("href"))
        else {
            continue;
        };
        let (href, _) = resolve(&package.name, href);
        // One that's missing or damaged leaves the rest readable.
        let measure = match epub.text(&href) {
            Ok(text) if reference.attribute("linear") != Some("no") => measure(&text),
            _ => Measure::default(),
        };
        index.documents.push(Document {
            href: href.clone(),
            start: index.length,
            length: measure.length,
        });
        ids.insert(href, (index.length, measure.ids));
        index.length += measure.length;
    }
    if index.documents.is_empty() {
        bail!("it has no text");
    }

    let nav = items.values().find(|n| {
        let properties = n.attribute("properties").unwrap_or_default();
        properties.split_whitespace().any(|p| p == "nav")
    });
    let ncx = spine
        .attribute("toc")
        .and_then(|id| items.get(id))
        .or_else(|| {
            let ncx = Some("application/x-dtbncx+xml");
            items.values().find(|n| n.attribute("media-type") == ncx)
        });
    for (item, links) in [(nav, from_nav as fn(&Xml) -> Vec<Link>), (ncx, from_ncx)] {
        let Some(href) = item.and_then(|n| n.attribute("href")) else {
            continue;
        };
        let (from, _) = resolve(&package.name, href);
        let Ok(text) = epub.text(&from) else {
            continue;
        };
        let text = with_entities(&text);
        let Ok(document) = xml(&text) else {
            continue;
        };
        for (title, depth, href) in links(&document).into_iter().take(MOST) {
            let (href, fragment) = resolve(&from, &href);
            let Some((start, ids)) = ids.get(&href) else {
                continue;
            };
            let into = fragment.as_ref().and_then(|f| ids.get(f)).copied();
            index.headings.push(Heading {
                title,
                depth,
                href: match fragment {
                    Some(fragment) => format!("{href}#{fragment}"),
                    None => href,
                },
                start: start + into.unwrap_or(0),
            });
        }
        if !index.headings.is_empty() {
            break;
        }
    }
    Ok(Info {
        details: package_details(&opf),
        index,
        has_cover: cover_name(&package, &opf).is_some(),
    })
}

pub fn cover(file: impl Read + Seek) -> Result<Vec<u8>> {
    let mut epub = Epub::open(file)?;
    let package = package(&mut epub)?;
    let opf = xml(&package.text)?;
    let name = cover_name(&package, &opf).context("it has no cover")?;
    epub.bytes(&name)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::{fs::File, io::Write, path::Path};
    use zip::write::SimpleFileOptions;

    /// Writes an EPUB with these files and returns where it is.
    pub fn write(path: &Path, files: &[(&str, &str)]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        let container = r#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles>
            <rootfile full-path="OEBPS/book.opf"/></rootfiles></container>"#;
        for (name, text) in files.iter().chain(&[("META-INF/container.xml", container)]) {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    const OPF: &str = r##"<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
      <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
        <dc:title id="t">Emma</dc:title>
        <dc:creator id="c">Jane Austen</dc:creator>
        <meta refines="#c" property="role">aut</meta>
        <dc:contributor id="n">Some Reader</dc:contributor>
        <meta refines="#n" property="role">nrt</meta>
        <dc:identifier>urn:isbn:9780141439587</dc:identifier>
        <dc:date>1815-12-23</dc:date>
        <dc:description>&lt;p&gt;One.&lt;/p&gt;&lt;p&gt;Two.&lt;/p&gt;</dc:description>
        <meta property="belongs-to-collection" id="s">Austen</meta>
        <meta refines="#s" property="group-position">4</meta>
      </metadata>
      <manifest>
        <item id="nav" href="nav.xhtml" properties="nav"/>
        <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
        <item id="img" href="i/c%20v.jpg" media-type="image/jpeg" properties="cover-image"/>
        <item id="one" href="text/one.xhtml"/>
        <item id="two" href="text/two.xhtml"/>
      </manifest>
      <spine toc="ncx"><itemref idref="one"/><itemref idref="gone"/><itemref idref="two"/></spine>
    </package>"##;

    const ONE: &str = "<html><head><title/></head><body><p>ab c&nbsp;d</p></body></html>";
    // Not well-formed.
    const TWO: &str = "<html><head><title>no</title></head><body><h1>12345</h1><script>x</script><br><p id='b'>67 89</body></html>";
    const NAV: &str = r#"<html xmlns:epub="http://www.idpf.org/2007/ops"><body><nav epub:type="toc"><ol>
      <li><a href="text/one.xhtml">I. <b>One</b></a><ol><li><a href="text/two.xhtml#b">Inside</a></li></ol></li>
      <li><a href="text/missing.xhtml">Gone</a></li></ol></nav></body></html>"#;

    #[test]
    fn a_book_is_read() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.epub");
        write(
            &path,
            &[
                ("OEBPS/book.opf", OPF),
                ("OEBPS/nav.xhtml", NAV),
                ("OEBPS/text/one.xhtml", ONE),
                ("OEBPS/text/two.xhtml", TWO),
                ("OEBPS/i/c v.jpg", "image"),
            ],
        );
        let book = read(File::open(&path).unwrap()).unwrap();
        assert_eq!(book.details.title, "Emma");
        assert_eq!(book.details.authors, ["Jane Austen"]);
        assert_eq!(book.details.narrators, ["Some Reader"]);
        assert_eq!(book.details.isbn.as_deref(), Some("9780141439587"));
        assert_eq!(book.details.year, Some(1815));
        assert_eq!(book.details.description.as_deref(), Some("One.\n\nTwo."));
        assert_eq!(book.details.series[0].number.as_deref(), Some("4"));
        // "abcd", then "12345" and "6789".
        assert_eq!(book.index.length, 13);
        assert_eq!(book.index.documents[1].start, 4);
        let headings: Vec<_> = book
            .index
            .headings
            .iter()
            .map(|h| (h.title.as_str(), h.depth, h.start))
            .collect();
        assert_eq!(headings, [("I. One", 0, 0), ("Inside", 1, 9)]);
        assert_eq!(cover(File::open(&path).unwrap()).unwrap(), b"image");
    }

    #[test]
    fn older_books_have_an_ncx() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.epub");
        let ncx = r#"<ncx><navMap><navPoint><navLabel><text>Part</text></navLabel><content src="text/one.xhtml"/>
          <navPoint><navLabel><text>Two</text></navLabel><content src="text/two.xhtml"/></navPoint></navPoint></navMap></ncx>"#;
        write(
            &path,
            &[
                ("OEBPS/book.opf", OPF),
                ("OEBPS/toc.ncx", ncx),
                ("OEBPS/text/one.xhtml", ONE),
                ("OEBPS/text/two.xhtml", TWO),
            ],
        );
        let index = read(File::open(&path).unwrap()).unwrap().index;
        assert_eq!(index.headings[1].title, "Two");
        assert_eq!((index.headings[1].depth, index.headings[1].start), (1, 4));
        // The cover it names isn't there.
        assert!(cover(File::open(&path).unwrap()).is_err());
    }

    #[test]
    fn what_isnt_a_book_is_an_error() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.epub");
        std::fs::write(&path, "not a zip").unwrap();
        assert!(read(File::open(&path).unwrap()).is_err());
        write(&path, &[("OEBPS/book.opf", "<package/>")]);
        assert!(read(File::open(&path).unwrap()).is_err());
    }

    /// Books that took hours before, by what was done for each element.
    #[test]
    fn hostile_books_are_read_quickly() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.epub");
        let many = (0..50_000)
            .map(|i| format!("<dc:creator id='c{i}'>x</dc:creator><meta refines='#c{i}' property='y'>z</meta>"))
            .collect::<String>();
        let nested = "<dc:title>".repeat(300) + "t" + &"</dc:title>".repeat(300);
        let description = format!(
            "<dc:description>{}</dc:description>",
            "&lt;div&gt;".repeat(200_000)
        );
        let deep = "<div>".repeat(500_000) + "x";
        for metadata in [many, nested, description] {
            let opf = format!(
                "<package xmlns:dc='d'><metadata>{metadata}</metadata><manifest>\
                 <item id='a' href='a.xhtml'/></manifest><spine><itemref idref='a'/></spine></package>"
            );
            write(&path, &[("OEBPS/book.opf", &opf), ("OEBPS/a.xhtml", &deep)]);
            let started = std::time::Instant::now();
            assert_eq!(read(File::open(&path).unwrap()).unwrap().index.length, 1);
            assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
        }
    }

    #[test]
    fn links_are_resolved() {
        assert_eq!(
            resolve("a/b/c.xhtml", "../d%20e.xhtml#f"),
            ("a/d e.xhtml".into(), Some("f".into()))
        );
        assert_eq!(resolve("a/c.xhtml", "#f").0, "a/c.xhtml");
        assert_eq!(resolve("c.xhtml", "../../d").0, "d");
        assert_eq!(decode("100%"), "100%");
    }
}
