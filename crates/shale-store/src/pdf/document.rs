//! Object index over an untrusted PDF: finds indirect objects (including those
//! packed in object streams), resolves references, and maps every content
//! stream to the resource dictionary that names its fonts.
//!
//! Values stay as raw byte slices and are parsed on demand. All parsing is
//! iterative, nesting is capped, and every byte examined is paid for through a
//! [`Reader`], so crafted files that share or overlap large values cannot cause
//! quadratic work.

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};

use super::reader::{Reader, WorkMeter};
use super::{
    InflateError, StreamDictInfo, StreamFilter, decompress_flate_bounded, find_endstream_keyword,
    find_next_stream_keyword, is_pdf_delimiter, is_pdf_whitespace, parse_pdf_number,
};

/// Allowance for looking at objects, fonts, and CMaps of one document. A real
/// document looks at each of their bytes a few times.
pub(super) const MAX_PARSE_WORK_BYTES: usize = 128 * 1024 * 1024;

/// Maximum indirect objects indexed per document.
const MAX_INDEXED_OBJECTS: usize = 256 * 1024;

/// Maximum entries read from one dictionary or array.
const MAX_CONTAINER_ITEMS: usize = 64 * 1024;

/// Maximum nesting of dictionaries and arrays inside one value.
const MAX_VALUE_NESTING: usize = 64;

/// Maximum hops followed through references that point at other references.
const MAX_REFERENCE_HOPS: usize = 8;

/// Maximum `/Parent` levels searched for inherited page resources.
const MAX_PAGE_TREE_DEPTH: usize = 32;

/// What a stream is for, judged from its own dictionary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamRole {
    /// Page content, a form, or something unlabelled that may hold text.
    MaybeText,
    ObjectStream,
    CrossReference,
    /// Images, font programs, and metadata, which never hold page text.
    NeverText,
}

/// One `stream ... endstream` body with the bytes that precede it.
#[derive(Debug)]
pub(super) struct StreamRecord<'a> {
    pub(super) dict: &'a [u8],
    pub(super) body: &'a [u8],
    pub(super) info: StreamDictInfo,
    pub(super) role: StreamRole,
    /// Bytes between the previous stream and this one, where objects live.
    gap: &'a [u8],
}

/// Splits a file into its streams and the object bytes around them.
///
/// Returns the streams in file order and the bytes after the last one.
pub(super) fn scan_streams<'a>(
    bytes: &'a [u8],
    layout_work: &WorkMeter,
) -> (Vec<StreamRecord<'a>>, &'a [u8]) {
    let file = Reader::new(bytes, layout_work);
    let mut records = Vec::new();
    let mut pos = 0usize;
    while let Some((kw_start, body_start)) = find_next_stream_keyword(&file, pos) {
        let dict = super::extract_preceding_dict(&file, kw_start, pos).unwrap_or_default();
        let info = super::parse_stream_dict(file.over(dict));
        let Some((body_end, next_pos)) = find_endstream_keyword(&file, body_start, info.length)
        else {
            break;
        };
        records.push(StreamRecord {
            dict,
            body: &bytes[body_start..body_end],
            info,
            role: stream_role(file.over(dict), info),
            gap: &bytes[pos..kw_start],
        });
        pos = next_pos;
    }
    (records, &bytes[pos..])
}

fn stream_role(mut dict: Reader<'_, '_>, info: StreamDictInfo) -> StreamRole {
    if info.is_image {
        return StreamRole::NeverText;
    }
    let entries = read_dict_entries(&mut dict);
    // Objects are not indexed yet, so only direct names can be read here.
    let name = |key: &[u8]| entry(&entries, key).and_then(|value| dict.over(value).read_name());
    match name(b"Type") {
        Some(b"ObjStm") => return StreamRole::ObjectStream,
        Some(b"XRef") => return StreamRole::CrossReference,
        Some(b"Metadata" | b"CMap") => return StreamRole::NeverText,
        _ => {}
    }
    let is_font_program = entry(&entries, b"Length1").is_some()
        || matches!(
            name(b"Subtype"),
            Some(b"Type1C" | b"CIDFontType0C" | b"OpenType")
        );
    if is_font_program {
        StreamRole::NeverText
    } else {
        StreamRole::MaybeText
    }
}

/// Page that owns a content stream, and the resources in force for it.
#[derive(Debug, Clone, Copy)]
pub(super) struct StreamOwner<'a> {
    /// Page object number for page content. `None` for a form drawn by a page.
    pub(super) page: Option<u32>,
    pub(super) resources: Option<&'a [u8]>,
}

#[derive(Debug)]
pub(super) struct Document<'a> {
    records: &'a [StreamRecord<'a>],
    /// Ordered so that results do not depend on hash order.
    objects: BTreeMap<u32, &'a [u8]>,
    stream_by_object: HashMap<u32, usize>,
    /// Object number each stream was defined under, by stream index.
    stream_objects: Vec<Option<u32>>,
    owners: HashMap<usize, StreamOwner<'a>>,
    /// Value of `/Root` in the newest trailer that has one.
    root: Option<&'a [u8]>,
    /// Whether `owners` lists everything that the current pages show.
    knows_page_content: bool,
    has_fonts: bool,
    has_unread_objects: bool,
    encrypted: bool,
    page_count: usize,
    page_count_complete: bool,
    /// Pays for all parsing of objects, fonts, and CMaps.
    work: &'a WorkMeter,
}

impl<'a> Document<'a> {
    /// Indexes all objects. `object_streams` holds the decoded body of each
    /// `ObjStm` record, or `None` where a record is not one or is unreadable.
    /// `layout_work` pays for finding objects, and `work` for reading them.
    pub(super) fn index(
        records: &'a [StreamRecord<'a>],
        tail: &'a [u8],
        object_streams: &'a [Option<Cow<'a, [u8]>>],
        layout_work: &WorkMeter,
        work: &'a WorkMeter,
    ) -> Self {
        let mut doc = Self {
            records,
            objects: BTreeMap::new(),
            stream_by_object: HashMap::new(),
            stream_objects: Vec::with_capacity(records.len()),
            owners: HashMap::new(),
            root: None,
            knows_page_content: false,
            has_fonts: false,
            has_unread_objects: false,
            encrypted: false,
            page_count: 0,
            page_count_complete: false,
            work,
        };

        // File order matters: an incremental update appends the newer definition.
        for (idx, record) in records.iter().enumerate() {
            let number = doc.index_gap(record.gap, layout_work);
            if let Some(number) = number {
                doc.stream_by_object.insert(number, idx);
            }
            doc.stream_objects.push(number);
            match record.role {
                StreamRole::ObjectStream => {
                    match object_streams.get(idx).and_then(Option::as_deref) {
                        Some(body) => doc.index_object_stream(record.dict, body),
                        None => doc.has_unread_objects = true,
                    }
                }
                StreamRole::CrossReference => doc.read_trailer(record.dict),
                StreamRole::MaybeText | StreamRole::NeverText => {}
            }
        }
        doc.index_gap(tail, layout_work);
        doc.assign_owners();
        doc
    }

    pub(super) fn is_encrypted(&self) -> bool {
        self.encrypted
    }

    pub(super) fn page_count(&self) -> (usize, bool) {
        (self.page_count, self.page_count_complete)
    }

    /// Whether the file is known, or has to be assumed, to define fonts.
    ///
    /// Only when it does not is it reasonable to read strings as plain text.
    pub(super) fn defines_fonts(&self) -> bool {
        self.has_fonts || self.has_unread_objects || self.is_out_of_work()
    }

    /// Whether a stream without an owner is known not to be content of a page.
    ///
    /// Editors often write changed page content under a new object number and
    /// leave the old stream in the file, where nothing refers to it any more.
    pub(super) fn knows_page_content(&self) -> bool {
        self.knows_page_content
    }

    pub(super) fn owner(&self, stream_idx: usize) -> Option<StreamOwner<'a>> {
        self.owners.get(&stream_idx).copied()
    }

    /// Whether a later object with the same number replaced this stream.
    pub(super) fn is_superseded(&self, stream_idx: usize) -> bool {
        self.stream_objects
            .get(stream_idx)
            .copied()
            .flatten()
            .is_some_and(|number| self.stream_by_object.get(&number) != Some(&stream_idx))
    }

    pub(super) fn work(&self) -> &'a WorkMeter {
        self.work
    }

    /// Whether objects may look empty because the work allowance is used up.
    pub(super) fn is_out_of_work(&self) -> bool {
        self.work.is_used_up()
    }

    /// Follows references until a direct value is reached, and returns the bytes
    /// from its first character on.
    ///
    /// Objects start right after `obj` or at an offset that the file chooses, so
    /// there can be any amount of white space in front of the value.
    pub(super) fn resolve(&self, mut value: &'a [u8]) -> Option<&'a [u8]> {
        for _ in 0..MAX_REFERENCE_HOPS {
            let mut reader = Reader::new(value, self.work);
            reader.skip_blank();
            let start = reader.pos();
            let target = reader.read_reference();
            if self.is_out_of_work() {
                return None;
            }
            match target {
                Some(number) => value = self.objects.get(&number).copied()?,
                None => return value.get(start..),
            }
        }
        None
    }

    /// Reads the entries of a dictionary value, following a reference to it.
    pub(super) fn dict(&self, value: &'a [u8]) -> Vec<(&'a [u8], &'a [u8])> {
        self.resolve(value)
            .map(|value| read_dict_entries(&mut Reader::new(value, self.work)))
            .unwrap_or_default()
    }

    /// Reads the items of an array value, following a reference to it.
    pub(super) fn array(&self, value: &'a [u8]) -> Option<Vec<&'a [u8]>> {
        read_array_items(&mut Reader::new(self.resolve(value)?, self.work))
    }

    /// Reads a name value, following a reference to it.
    pub(super) fn name(&self, value: &'a [u8]) -> Option<&'a [u8]> {
        Reader::new(self.resolve(value)?, self.work).read_name()
    }

    /// Reads a non-negative integer value, following a reference to it.
    pub(super) fn unsigned(&self, value: &'a [u8]) -> Option<usize> {
        Reader::new(self.resolve(value)?, self.work).read_unsigned()
    }

    /// Reads a number value, following a reference to it.
    pub(super) fn number(&self, value: &'a [u8]) -> Option<f64> {
        let token = Reader::new(self.resolve(value)?, self.work).read_token();
        parse_pdf_number(token).filter(|number| number.is_finite())
    }

    /// Reads the name under `key` in entries returned by [`Document::dict`].
    pub(super) fn name_entry(
        &self,
        entries: &[(&'a [u8], &'a [u8])],
        key: &[u8],
    ) -> Option<&'a [u8]> {
        entry(entries, key).and_then(|value| self.name(value))
    }

    /// Object number that `value` refers to, if it is a reference.
    fn reference(&self, value: &[u8]) -> Option<u32> {
        Reader::new(value, self.work).read_reference()
    }

    /// Index of the stream that `value` refers to.
    pub(super) fn stream_index(&self, value: &[u8]) -> Option<usize> {
        self.stream_by_object.get(&self.reference(value)?).copied()
    }

    /// Raw stream body and filter.
    pub(super) fn stream(&self, idx: usize) -> Option<&'a StreamRecord<'a>> {
        self.records.get(idx)
    }

    fn insert_object(&mut self, number: u32, value: &'a [u8]) {
        if self.objects.len() >= MAX_INDEXED_OBJECTS && !self.objects.contains_key(&number) {
            self.has_unread_objects = true;
            return;
        }
        self.objects.insert(number, value);
        self.stream_by_object.remove(&number);
    }

    /// Indexes `N G obj` definitions and trailers, returning the last object number.
    fn index_gap(&mut self, gap: &'a [u8], layout_work: &WorkMeter) -> Option<u32> {
        let reader = Reader::new(gap, layout_work);
        let mut last = None;
        let mut cursor = 0usize;
        while let Some(kw_start) = reader.find(cursor, b"obj") {
            cursor = kw_start + b"obj".len();
            if let Some(number) = object_number_before(&reader, kw_start) {
                self.insert_object(number, &gap[cursor..]);
                last = Some(number);
            }
        }

        cursor = 0;
        while let Some(kw_start) = reader.find(cursor, b"trailer") {
            cursor = kw_start + b"trailer".len();
            self.read_trailer(&gap[cursor..]);
        }
        last
    }

    fn read_trailer(&mut self, dict: &'a [u8]) {
        let entries = self.dict(dict);
        // Trailers are read in file order, so the newest revision wins.
        self.root = entry(&entries, b"Root").or(self.root);
        if entry(&entries, b"Encrypt").is_some_and(|value| !value.starts_with(b"null")) {
            self.encrypted = true;
        }
    }

    /// Indexes the objects packed in a decoded `ObjStm` body (PDF 1.7 §7.5.7).
    fn index_object_stream(&mut self, dict: &'a [u8], body: &'a [u8]) {
        let entries = self.dict(dict);
        let integer = |key: &[u8]| entry(&entries, key).and_then(|value| self.unsigned(value));
        let (Some(count), Some(first)) = (integer(b"N"), integer(b"First")) else {
            self.has_unread_objects = true;
            return;
        };
        let mut header = Reader::new(body, self.work);
        for _ in 0..count.min(MAX_INDEXED_OBJECTS) {
            let (Some(number), Some(offset)) = (header.read_unsigned(), header.read_unsigned())
            else {
                break;
            };
            if let Ok(number) = u32::try_from(number)
                && let Some(value) = first
                    .checked_add(offset)
                    .and_then(|start| body.get(start..))
            {
                self.insert_object(number, value);
            }
        }
    }

    /// Links content streams to the pages that show them, directly or through
    /// forms, patterns, and annotations.
    fn assign_owners(&mut self) {
        // Pages come first, so that a file which uses up the work allowance
        // loses its unused objects and not its text.
        let (mut pages, has_missing_pages) = self.pages_in_tree();
        if pages.is_empty() || has_missing_pages {
            // Without a usable page tree, every page object has to count.
            pages = self
                .objects
                .iter()
                .filter(|&(_, &value)| self.name_entry(&self.dict(value), b"Type") == Some(b"Page"))
                .map(|(&number, _)| number)
                .collect();
        }

        let mut owners: HashMap<usize, StreamOwner<'a>> = HashMap::new();
        let mut inherited: HashMap<u32, Option<&'a [u8]>> = HashMap::new();
        let mut seen_resources: HashSet<usize> = HashSet::new();
        let mut has_fonts = false;

        for &number in &pages {
            let entries = self
                .objects
                .get(&number)
                .map(|&value| self.dict(value))
                .unwrap_or_default();
            let resources = entry(&entries, b"Resources")
                .or_else(|| self.inherited_resources(entry(&entries, b"Parent")?, &mut inherited))
                .and_then(|value| self.resolve(value));

            if let Some(contents) = entry(&entries, b"Contents") {
                let parts = self
                    .array(contents)
                    .unwrap_or_else(|| Vec::from([contents]));
                for part in parts {
                    if let Some(idx) = self.stream_index(part) {
                        owners.entry(idx).or_insert(StreamOwner {
                            page: Some(number),
                            resources,
                        });
                    }
                }
            }

            // Each stream is linked once and each resource dictionary read once,
            // which ends cycles and bounds both lists.
            let mut drawn: Vec<(usize, Option<&'a [u8]>)> = self
                .annotation_streams(&entries)
                .into_iter()
                .map(|idx| (idx, resources))
                .collect();
            let mut pending = Vec::from_iter(resources);
            loop {
                for (idx, resources) in drawn.drain(..) {
                    if let Entry::Vacant(slot) = owners.entry(idx) {
                        slot.insert(StreamOwner {
                            page: None,
                            resources,
                        });
                        pending.extend(self.own_resources(idx));
                    }
                }
                let Some(current) = pending.pop() else { break };
                if !seen_resources.insert(current.as_ptr() as usize) {
                    continue;
                }
                let resource_entries = self.dict(current);
                has_fonts |= entry(&resource_entries, b"Font").is_some();
                for key in [&b"XObject"[..], b"Pattern"] {
                    let targets = entry(&resource_entries, key)
                        .map(|value| self.dict(value))
                        .unwrap_or_default();
                    drawn.extend(
                        targets
                            .iter()
                            .filter_map(|&(_, target)| self.stream_index(target))
                            .map(|idx| (idx, Some(current))),
                    );
                }
            }
        }

        has_fonts = has_fonts
            || self.objects.values().any(|&value| {
                let entries = self.dict(value);
                entry(&entries, b"BaseFont").is_some()
                    || self.name_entry(&entries, b"Type") == Some(b"Font")
            });
        self.owners = owners;
        self.has_fonts = has_fonts;
        self.page_count = pages.len();
        // A page may hide in an object that was not read or is missing.
        self.knows_page_content = !pages.is_empty()
            && !self.has_unread_objects
            && !has_missing_pages
            && !self.is_out_of_work();
        self.page_count_complete = self.knows_page_content;
    }

    /// Lists the page objects of the current revision in reading order, and says
    /// whether the page tree names a page that was not found.
    fn pages_in_tree(&self) -> (Vec<u32>, bool) {
        let mut pages = Vec::new();
        let mut has_missing_pages = false;
        let mut pending = Vec::from_iter(
            self.root
                .and_then(|root| self.reference(entry(&self.dict(root), b"Pages")?)),
        );
        // Every object is visited at most once, which ends cycles and bounds the walk.
        let mut visited: HashSet<u32> = pending.iter().copied().collect();
        while let Some(number) = pending.pop() {
            let value = self
                .objects
                .get(&number)
                .and_then(|&value| self.resolve(value));
            let entries = value.map(|value| self.dict(value)).unwrap_or_default();
            if entries.is_empty() {
                has_missing_pages = true;
                continue;
            }
            let Some(kids) = entry(&entries, b"Kids") else {
                if self.name_entry(&entries, b"Type") != Some(b"Pages") {
                    pages.push(number);
                }
                continue;
            };
            let Some(kids) = self.array(kids) else {
                has_missing_pages = true;
                continue;
            };
            has_missing_pages |= kids.len() >= MAX_CONTAINER_ITEMS;
            for kid in kids.into_iter().rev() {
                match self.reference(kid) {
                    Some(kid) if visited.insert(kid) => pending.push(kid),
                    Some(_) => {}
                    None => has_missing_pages = true,
                }
            }
        }
        (pages, has_missing_pages)
    }

    /// Streams drawn by the annotations of a page, such as filled form fields.
    fn annotation_streams(&self, page: &[(&'a [u8], &'a [u8])]) -> Vec<usize> {
        let annotations = entry(page, b"Annots")
            .and_then(|value| self.array(value))
            .unwrap_or_default();
        let mut streams = Vec::new();
        for annotation in annotations {
            let entries = self.dict(annotation);
            let Some(normal) =
                entry(&entries, b"AP").and_then(|appearance| entry(&self.dict(appearance), b"N"))
            else {
                continue;
            };
            if let Some(idx) = self.stream_index(normal) {
                streams.push(idx);
            } else if let Some(state) = self.name_entry(&entries, b"AS") {
                // One stream per state, such as a ticked and an empty box.
                let states = self.dict(normal);
                streams.extend(entry(&states, state).and_then(|value| self.stream_index(value)));
            }
        }
        streams
    }

    /// Resources that a stream names in its own dictionary.
    pub(super) fn own_resources(&self, stream_idx: usize) -> Option<&'a [u8]> {
        let record = self.records.get(stream_idx)?;
        if record.role != StreamRole::MaybeText {
            return None;
        }
        self.resolve(entry(&self.dict(record.dict), b"Resources")?)
    }

    fn inherited_resources(
        &self,
        parent: &'a [u8],
        cache: &mut HashMap<u32, Option<&'a [u8]>>,
    ) -> Option<&'a [u8]> {
        let mut visited = Vec::new();
        let mut next = self.reference(parent);
        let mut found = None;
        while let Some(number) = next {
            if let Some(&cached) = cache.get(&number) {
                found = cached;
                break;
            }
            if visited.len() >= MAX_PAGE_TREE_DEPTH || visited.contains(&number) {
                break;
            }
            visited.push(number);
            let entries = self
                .objects
                .get(&number)
                .map(|&value| self.dict(value))
                .unwrap_or_default();
            found = entry(&entries, b"Resources");
            if found.is_some() {
                break;
            }
            next = entry(&entries, b"Parent").and_then(|value| self.reference(value));
        }
        for number in visited {
            cache.insert(number, found);
        }
        found
    }
}

/// Decodes a whole stream body within `max_bytes` and the shared inflate budget.
pub(super) fn read_stream_body<'a>(
    record: &StreamRecord<'a>,
    max_bytes: usize,
    inflate_budget: &mut usize,
) -> Result<Cow<'a, [u8]>, InflateError> {
    match record.info.filter {
        StreamFilter::None if record.body.len() <= max_bytes => Ok(Cow::Borrowed(record.body)),
        StreamFilter::None => Err(InflateError::LimitExceeded),
        StreamFilter::FlateDecode if *inflate_budget == 0 => Err(InflateError::LimitExceeded),
        StreamFilter::FlateDecode => {
            decompress_flate_bounded(record.body, max_bytes, inflate_budget).map(Cow::Owned)
        }
        StreamFilter::Unsupported => Err(InflateError::InvalidData),
    }
}

/// Finds a key in entries returned by [`Document::dict`].
pub(super) fn entry<'a>(entries: &[(&'a [u8], &'a [u8])], key: &[u8]) -> Option<&'a [u8]> {
    entries
        .iter()
        .find(|(name, _)| *name == key)
        .map(|&(_, value)| value)
}

/// Replaces `#XX` escapes in a name (PDF 1.7 §7.3.5).
pub(super) fn unescape_name(name: &[u8]) -> Cow<'_, [u8]> {
    if !name.contains(&b'#') {
        return Cow::Borrowed(name);
    }
    let mut out = Vec::with_capacity(name.len());
    let mut i = 0usize;
    while let Some(&b) = name.get(i) {
        let escaped = (b == b'#')
            .then(|| {
                let hi = super::hex_nibble(*name.get(i + 1)?)?;
                let lo = super::hex_nibble(*name.get(i + 2)?)?;
                Some((hi << 4) | lo)
            })
            .flatten();
        match escaped {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(b);
                i += 1;
            }
        }
    }
    Cow::Owned(out)
}

/// Parses the `N G ` that must precede an `obj` keyword, reading backwards.
fn object_number_before(reader: &Reader<'_, '_>, kw_start: usize) -> Option<u32> {
    let back_over = |end: usize, max: usize, accept: fn(u8) -> bool| {
        let mut start = end;
        while start > 0 && end - start < max && reader.byte(start - 1).is_some_and(accept) {
            start -= 1;
        }
        start
    };
    let is_digit = |b: u8| b.is_ascii_digit();

    let generation_end = back_over(kw_start, 16, is_pdf_whitespace);
    let generation_start = back_over(generation_end, 5, is_digit);
    let number_end = back_over(generation_start, 16, is_pdf_whitespace);
    let number_start = back_over(number_end, 10, is_digit);
    if generation_end == kw_start
        || generation_start == generation_end
        || number_end == generation_start
        || number_start == number_end
    {
        return None;
    }
    std::str::from_utf8(reader.range(number_start..number_end)?)
        .ok()?
        .parse()
        .ok()
}

/// Reads top-level dictionary entries, stopping quietly at the first malformed one.
fn read_dict_entries<'a>(reader: &mut Reader<'a, '_>) -> Vec<(&'a [u8], &'a [u8])> {
    let mut entries = Vec::new();
    reader.skip_blank();
    if !reader.is_double(b'<') {
        return entries;
    }
    reader.advance(2);
    while entries.len() < MAX_CONTAINER_ITEMS {
        reader.skip_blank();
        let Some(key) = reader.read_name() else {
            break;
        };
        let Some(value) = read_value(reader) else {
            break;
        };
        entries.push((key, value));
    }
    entries
}

fn read_array_items<'a>(reader: &mut Reader<'a, '_>) -> Option<Vec<&'a [u8]>> {
    reader.skip_blank();
    if reader.peek() != Some(b'[') {
        return None;
    }
    reader.advance(1);
    let mut items = Vec::new();
    while items.len() < MAX_CONTAINER_ITEMS {
        reader.skip_blank();
        if matches!(reader.peek(), None | Some(b']')) {
            break;
        }
        let Some(item) = read_value(reader) else {
            break;
        };
        items.push(item);
    }
    Some(items)
}

fn read_value<'a>(reader: &mut Reader<'a, '_>) -> Option<&'a [u8]> {
    reader.skip_blank();
    let start = reader.pos();
    skip_value(reader).then(|| reader.since(start))
}

/// Moves over one complete value. Returns `false` if it is malformed,
/// unterminated, or nested deeper than [`MAX_VALUE_NESTING`], and also if the work
/// allowance ends before the value does.
pub(super) fn skip_value(reader: &mut Reader<'_, '_>) -> bool {
    // `true` marks an open dictionary, `false` an open array.
    let mut open: Vec<bool> = Vec::new();
    loop {
        reader.skip_blank();
        let Some(b) = reader.peek() else {
            return false;
        };
        let is_double = matches!(b, b'<' | b'>') && reader.is_double(b);
        match b {
            b'<' if is_double => {
                open.push(true);
                reader.advance(2);
            }
            b'[' => {
                open.push(false);
                reader.advance(1);
            }
            b'>' if is_double && open.last() == Some(&true) => {
                open.pop();
                reader.advance(2);
            }
            b']' if open.last() == Some(&false) => {
                open.pop();
                reader.advance(1);
            }
            b'/' => {
                reader.read_name();
            }
            b'(' => {
                if !reader.skip_literal() {
                    return false;
                }
            }
            b'<' => {
                if !reader.skip_hex() {
                    return false;
                }
            }
            _ if is_pdf_delimiter(b) => return false,
            _ => {
                if !b.is_ascii_digit() || reader.read_reference().is_none() {
                    reader.read_token();
                }
            }
        }
        if reader.is_out_of_work() {
            return false;
        }
        if open.is_empty() {
            return true;
        }
        if open.len() > MAX_VALUE_NESTING {
            return false;
        }
    }
}
