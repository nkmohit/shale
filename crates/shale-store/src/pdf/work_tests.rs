//! Small hostile files that ask for a huge amount of work.
//!
//! The tests count the bytes that are looked at instead of measuring time, so they
//! give the same answer on every machine.

use std::cell::Cell;
use std::io::Write as _;

use flate2::{Compression, write::ZlibEncoder};

use super::document::MAX_PARSE_WORK_BYTES;
use super::reader::{MAX_LOOKS_PER_BYTE, WorkMeter};
use super::{PdfText, PdfTextError, Work, read_with_work};

const MILLION: usize = 1_000_000;

struct Pdf(Vec<u8>);

impl Pdf {
    fn new() -> Self {
        Self(b"%PDF-1.7\n".to_vec())
    }

    fn object(mut self, number: usize, body: &str) -> Self {
        write!(self.0, "{number} 0 obj\n{body}\nendobj\n").expect("write");
        self
    }

    fn packed_stream(mut self, number: usize, extra: &str, packed: &[u8]) -> Self {
        let len = packed.len();
        write!(
            self.0,
            "{number} 0 obj\n<< {extra} /Filter /FlateDecode /Length {len} >>\nstream\n"
        )
        .expect("write");
        self.0.extend_from_slice(packed);
        self.0.extend_from_slice(b"\nendstream\nendobj\n");
        self
    }

    fn stream(self, number: usize, extra: &str, content: &[u8]) -> Self {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
        encoder.write_all(content).expect("zlib write");
        self.packed_stream(number, extra, &encoder.finish().expect("zlib finish"))
    }

    /// An object stream in which every number in `numbers` names the same `body`.
    fn shared_object(
        self,
        stream: usize,
        numbers: impl IntoIterator<Item = usize>,
        body: &str,
    ) -> Self {
        let mut content = String::new();
        let mut count = 0usize;
        for number in numbers {
            content.push_str(&format!("{number} 0 "));
            count += 1;
        }
        let first = content.len();
        content.push_str(body);
        self.stream(
            stream,
            &format!("/Type /ObjStm /N {count} /First {first}"),
            content.as_bytes(),
        )
    }

    /// Page 1 with content stream 2 and the given `/Font` entries.
    fn page(self, fonts: &str, content: &[u8]) -> Self {
        self.object(
            1,
            &format!("<< /Type /Page /Contents 2 0 R /Resources << /Font << {fonts} >> >> >>"),
        )
        .stream(2, "", content)
    }
}

struct Outcome {
    result: Result<PdfText, PdfTextError>,
    steps: usize,
    used_up_parsing: bool,
}

fn read(pdf: &Pdf, parsing_allowance: usize) -> Outcome {
    let work = Work {
        layout: WorkMeter::for_pass_over(pdf.0.len()),
        parsing: WorkMeter::new(parsing_allowance),
        content_steps: Cell::new(0),
    };
    let result = read_with_work(&pdf.0, &work);
    assert!(!work.layout.is_used_up(), "the file itself is read once");
    Outcome {
        result,
        steps: work.layout.spent() + work.parsing.spent() + work.content_steps.get(),
        used_up_parsing: work.parsing.is_used_up(),
    }
}

fn blanks(count: usize) -> String {
    " ".repeat(count)
}

#[test]
fn selecting_a_font_behind_blanks_again_and_again_scans_them_once() {
    // The font starts after 8 MB of white space, or its reference has them inside.
    let selections = b"/F1 1 Tf ".repeat(900_000);
    let behind_blanks = format!("{}<< /Type /Font >>", blanks(8 * MILLION));
    let split_reference = format!("5{} 0 R", blanks(8 * MILLION));
    for body in [&behind_blanks, &split_reference] {
        let pdf = Pdf::new()
            .page("/F1 3 0 R", &selections)
            .shared_object(4, [3], body);
        assert!(pdf.0.len() < 64 * 1024, "{} bytes", pdf.0.len());

        let outcome = read(&pdf, MAX_PARSE_WORK_BYTES);
        assert_eq!(outcome.result, Err(PdfTextError::NoText));
        assert!(outcome.steps > 16 * MILLION, "blanks and content count");
        assert!(outcome.steps < 80 * MILLION, "{} steps", outcome.steps);
    }
}

#[test]
fn a_page_tree_that_names_one_padded_object_many_times_runs_out_of_work() {
    let numbers = 1_000..61_000;
    let kids: String = numbers.clone().map(|kid| format!("{kid} 0 R ")).collect();
    let pdf = Pdf::new()
        .object(5, "<< /Type /Catalog /Pages 6 0 R >>")
        .object(6, &format!("<< /Type /Pages /Kids [{kids}] >>"))
        .object(7, "trailer << /Root 5 0 R >>")
        .shared_object(
            4,
            numbers,
            &format!("{}<< /Type /Page >>", blanks(7 * MILLION)),
        );
    assert!(pdf.0.len() < 2 * MILLION, "{} bytes", pdf.0.len());

    let allowance = 30 * MILLION;
    let outcome = read(&pdf, allowance);
    assert!(outcome.used_up_parsing);
    assert_eq!(outcome.result, Err(PdfTextError::TooLarge));
    // After the allowance is gone, each object costs a few refused steps at most.
    let limit = allowance + 40 * MILLION;
    assert!(outcome.steps < limit, "{} steps", outcome.steps);
}

/// A page that selects each of `fonts` fonts once. They are separate fonts to the
/// reader, although all of them name the same streams.
fn many_fonts(fonts: usize, font: &str) -> Pdf {
    let mut names = String::new();
    let mut content = b"BT ".to_vec();
    let mut pdf = Pdf::new();
    for number in 100..100 + fonts {
        names.push_str(&format!("/F{number} {number} 0 R "));
        write!(content, "/F{number} 1 Tf (A) Tj ").expect("write");
        pdf = pdf.object(number, font);
    }
    pdf.page(&names, &content)
}

#[test]
fn an_embedded_font_that_lists_glyphs_over_and_over_is_paid_for() {
    // 255 ranges of all 256 codes, and each lookup goes through 2,500 ranges.
    let ranges = 2_500u16;
    let mut program = vec![1, 0, 4, 1];
    program.extend([0, 1, 1, 1, 2, b'F']);
    let charset = program.len() as u16 + 13 + 2;
    let encoding = charset + 1 + 3 * ranges;
    program.extend([0, 1, 1, 1, 9, 28]);
    program.extend(charset.to_be_bytes());
    program.extend([15, 28]);
    program.extend(encoding.to_be_bytes());
    program.extend([16, 0, 0]);
    assert_eq!(program.len(), usize::from(charset));
    program.push(1);
    program.extend([0, 34, 0].repeat(usize::from(ranges)));
    program.extend([1, 255]);
    program.extend([0, 255].repeat(255));

    let pdf = many_fonts(
        500,
        "<< /Type /Font /Subtype /Type1 /FontDescriptor << /FontFile3 3 0 R >> >>",
    )
    .stream(3, "/Subtype /Type1C", &program);
    let allowance = 20 * MILLION;
    let outcome = read(&pdf, allowance);
    assert!(outcome.used_up_parsing);
    assert_eq!(outcome.result, Err(PdfTextError::TooLarge));
    assert!(
        outcome.steps < allowance + 10 * MILLION,
        "{} steps",
        outcome.steps
    );
}

#[test]
fn packed_data_that_unpacks_to_nothing_is_paid_for() {
    // Empty deflate blocks never use up an allowance for unpacked bytes.
    let mut packed = vec![0x78, 0x01];
    packed.extend([0, 0, 0, 0xFF, 0xFF].repeat(20_000));
    for font in [
        "<< /Type /Font /Subtype /Type0 /ToUnicode 3 0 R >>",
        "<< /Type /Font /Subtype /Type1 /FontDescriptor << /FontFile 3 0 R >> >>",
    ] {
        let pdf = many_fonts(500, font).packed_stream(3, "", &packed);
        let allowance = 5 * MILLION;
        let outcome = read(&pdf, allowance);
        assert!(outcome.used_up_parsing, "{font}");
        assert_eq!(outcome.result, Err(PdfTextError::TooLarge));
        assert!(
            outcome.steps < allowance + 10 * MILLION,
            "{} steps",
            outcome.steps
        );
    }
}

#[test]
fn work_in_a_content_stream_stays_proportional_to_its_length() {
    // Each code stands for 32 characters, and `ET` drops them before they count
    // towards the limit for text.
    let cmap = format!("1 beginbfchar <01> <{}> endbfchar", "2F47".repeat(32));
    let dropped = format!("BT /F1 1 Tf <{}> ET ", "01".repeat(10_000)).repeat(20);
    // Every dictionary is found to have no end only at the end of the stream.
    let unterminated = "<<(".repeat(100_000);
    // Inline image data that never ends.
    let images = "BI ID EI".repeat(50_000);
    for (content, at_least) in [
        (dropped, 12 * MILLION),
        (unterminated, 9 * MILLION),
        (images, 1),
    ] {
        let pdf = Pdf::new()
            .page("/F1 3 0 R", content.as_bytes())
            .object(3, "<< /Type /Font /Subtype /TrueType /ToUnicode 4 0 R >>")
            .stream(4, "", cmap.as_bytes());
        let outcome = read(&pdf, MAX_PARSE_WORK_BYTES);
        assert!(!outcome.used_up_parsing);
        assert!(outcome.steps > at_least, "{} steps", outcome.steps);
        // One allowance for the stream, one for skipping dictionaries, and one
        // string that is finished after the allowance has run out.
        let limit = 2 * MAX_LOOKS_PER_BYTE * content.len() + 2 * MILLION;
        assert!(outcome.steps < limit, "{} of {limit} steps", outcome.steps);
    }
}
