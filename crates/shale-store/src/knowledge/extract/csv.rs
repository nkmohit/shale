//! Bounded RFC 4180 CSV and TSV parser and normalizer for Knowledge ingestion.
//!
//! Handles quoted fields, escaped quotes (`""`), delimiters and line breaks inside
//! quoted cells, and header-aware row formatting so every chunk remains searchable
//! with its column labels while preserving 1-based row-to-line correspondence.

use super::{ExtractError, MAX_EXTRACTED_TEXT_BYTES, MAX_TEXT_FORMAT_INPUT_BYTES};

/// Maximum number of columns parsed per row.
pub const MAX_CSV_COLUMNS: usize = 1_024;

/// Maximum number of logical records parsed per file.
pub const MAX_CSV_ROWS: usize = 100_000;

/// Maximum length of a single header label considered for `Header: Value` formatting.
const MAX_HEADER_CELL_CHARS: usize = 48;

/// Maximum combined header byte length for repeating column labels on data rows.
const MAX_HEADER_ROW_BYTES: usize = 512;

/// Extracts searchable, chunkable lines from a CSV document.
pub fn extract_csv_text(input: &str) -> Result<String, ExtractError> {
    extract_delimited_text(input, ',', MAX_EXTRACTED_TEXT_BYTES)
}

/// Extracts searchable, chunkable lines from a TSV document.
pub fn extract_tsv_text(input: &str) -> Result<String, ExtractError> {
    extract_delimited_text(input, '\t', MAX_EXTRACTED_TEXT_BYTES)
}

/// Extracts delimited records using `delimiter` (`','` or `'\t'`), bounded by `max_text_bytes`.
pub fn extract_delimited_text(
    input: &str,
    delimiter: char,
    max_text_bytes: usize,
) -> Result<String, ExtractError> {
    if input.len() > MAX_TEXT_FORMAT_INPUT_BYTES {
        return Err(ExtractError::TooLarge);
    }
    let clean = input.strip_prefix('\u{feff}').unwrap_or(input);
    if clean.trim().is_empty() {
        return Err(ExtractError::NoText);
    }

    let mut reader = Rfc4180Reader::new(clean, delimiter);
    let mut row0: Vec<String> = Vec::new();
    if !reader.next_row(&mut row0)? {
        return Err(ExtractError::NoText);
    }

    let mut row_buf: Vec<String> = Vec::new();
    let has_row1 = reader.next_row(&mut row_buf)?;
    let has_headers = has_row1 && is_header_row(&row0);

    let mut out = String::with_capacity(clean.len().min(max_text_bytes).min(64 * 1024));
    let mut has_visible_text = false;

    let first_formatted = format_plain_row(&row0);
    if !append_formatted_row(
        &mut out,
        0,
        &first_formatted,
        &mut has_visible_text,
        max_text_bytes,
    ) && has_row1
    {
        let mut row_idx = 1usize;
        loop {
            let formatted = if has_headers {
                format_labeled_row(&row0, &row_buf)
            } else {
                format_plain_row(&row_buf)
            };
            if append_formatted_row(
                &mut out,
                row_idx,
                &formatted,
                &mut has_visible_text,
                max_text_bytes,
            ) {
                break;
            }
            if !reader.next_row(&mut row_buf)? {
                break;
            }
            row_idx += 1;
        }
    }

    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    if !has_visible_text || out.trim().is_empty() {
        Err(ExtractError::NoText)
    } else {
        Ok(out)
    }
}

fn append_formatted_row(
    out: &mut String,
    row_idx: usize,
    formatted: &str,
    has_visible_text: &mut bool,
    max_text_bytes: usize,
) -> bool {
    if !formatted.trim().is_empty() {
        *has_visible_text = true;
    }

    let needed = formatted.len() + usize::from(row_idx > 0);
    if out.len() + needed > max_text_bytes {
        let remaining = max_text_bytes.saturating_sub(out.len());
        if row_idx > 0 && remaining > 1 {
            out.push('\n');
            let keep = formatted.floor_char_boundary(remaining - 1);
            out.push_str(&formatted[..keep]);
        } else if row_idx == 0 && remaining > 0 {
            let keep = formatted.floor_char_boundary(remaining);
            out.push_str(&formatted[..keep]);
        }
        return true;
    }

    if row_idx > 0 {
        out.push('\n');
    }
    out.push_str(formatted);
    out.len() >= max_text_bytes
}

/// Streaming single-pass RFC 4180 record reader holding O(MAX_CSV_COLUMNS) scratch memory.
struct Rfc4180Reader<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    delimiter: char,
    rows_seen: usize,
    field: String,
}

impl<'a> Rfc4180Reader<'a> {
    fn new(input: &'a str, delimiter: char) -> Self {
        Self {
            chars: input.chars().peekable(),
            delimiter,
            rows_seen: 0,
            field: String::new(),
        }
    }

    fn next_row(&mut self, row: &mut Vec<String>) -> Result<bool, ExtractError> {
        row.clear();
        self.field.clear();
        let mut in_quotes = false;
        let mut at_field_start = true;

        while let Some(c) = self.chars.next() {
            if in_quotes {
                if c == '"' {
                    if self.chars.peek() == Some(&'"') {
                        let _ = self.chars.next();
                        self.field.push('"');
                    } else {
                        in_quotes = false;
                    }
                } else if c == '\r' {
                    if self.chars.peek() == Some(&'\n') {
                        let _ = self.chars.next();
                    }
                    self.field.push(' ');
                } else if c == '\n' || c == '\t' {
                    self.field.push(' ');
                } else {
                    self.field.push(c);
                }
            } else if c == '"' && at_field_start {
                in_quotes = true;
                at_field_start = false;
            } else if c == self.delimiter {
                if row.len() + 1 >= MAX_CSV_COLUMNS {
                    return Err(ExtractError::TooLarge);
                }
                row.push(normalize_cell(&self.field));
                self.field.clear();
                at_field_start = true;
            } else if c == '\r' || c == '\n' {
                if c == '\r' && self.chars.peek() == Some(&'\n') {
                    let _ = self.chars.next();
                }
                row.push(normalize_cell(&self.field));
                self.field.clear();
                if self.rows_seen >= MAX_CSV_ROWS {
                    return Err(ExtractError::TooLarge);
                }
                self.rows_seen += 1;
                return Ok(true);
            } else {
                self.field.push(c);
                at_field_start = false;
            }
        }

        // Flush the final record if there is trailing data on the last line without a newline.
        if !at_field_start || !row.is_empty() {
            row.push(normalize_cell(&self.field));
            self.field.clear();
            if self.rows_seen >= MAX_CSV_ROWS {
                return Err(ExtractError::TooLarge);
            }
            self.rows_seen += 1;
            return Ok(true);
        }

        Ok(false)
    }
}

fn normalize_cell(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = false;
    for c in raw.trim().chars() {
        if c.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    out
}

/// Detects whether row 0 is a plausible text header row worth repeating on data rows.
fn is_header_row(first: &[String]) -> bool {
    if first.len() < 2 {
        return false;
    }
    let total_bytes: usize = first.iter().map(String::len).sum();
    if total_bytes == 0 || total_bytes > MAX_HEADER_ROW_BYTES {
        return false;
    }

    let mut non_empty = 0usize;
    for (idx, cell) in first.iter().enumerate() {
        if cell.is_empty() {
            continue;
        }
        non_empty += 1;
        if cell.chars().count() > MAX_HEADER_CELL_CHARS {
            return false;
        }
        // Numeric-looking first row indicates headerless tabular data.
        if looks_numeric(cell) {
            return false;
        }
        // Duplicate header labels suggest data rather than column names.
        if first[..idx]
            .iter()
            .any(|prev| prev.eq_ignore_ascii_case(cell))
        {
            return false;
        }
    }

    non_empty * 2 >= first.len()
}

fn looks_numeric(s: &str) -> bool {
    let stripped = s
        .trim_start_matches(['$', '€', '£', '+', '-'])
        .trim_end_matches('%');
    !stripped.is_empty()
        && stripped.bytes().any(|b| b.is_ascii_digit())
        && stripped.replace(',', "").parse::<f64>().is_ok()
}

fn format_plain_row(row: &[String]) -> String {
    let mut out = String::new();
    for cell in row {
        if cell.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str(" | ");
        }
        out.push_str(cell);
    }
    out
}

fn format_labeled_row(headers: &[String], row: &[String]) -> String {
    let mut out = String::new();
    for (idx, cell) in row.iter().enumerate() {
        if cell.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str(" | ");
        }
        if let Some(header) = headers.get(idx).filter(|h| !h.is_empty()) {
            out.push_str(header);
            out.push_str(": ");
        }
        out.push_str(cell);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc4180_csv_with_quotes_escapes_multiline_cells_and_headers() {
        let csv = "Service,Region,Owner,Notes\r\n\
            auth-api,us-east-1,\"Alice \"\"Ops\"\" Smith\",\"Handles OAuth2, SAML\"\r\n\
            billing-worker,eu-west-1,Bob Jones,\"Line 1\r\nLine 2\"\r\n";

        let text = extract_csv_text(csv).expect("valid csv");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "Service | Region | Owner | Notes");
        assert_eq!(
            lines[1],
            "Service: auth-api | Region: us-east-1 | Owner: Alice \"Ops\" Smith | Notes: Handles OAuth2, SAML"
        );
        assert_eq!(
            lines[2],
            "Service: billing-worker | Region: eu-west-1 | Owner: Bob Jones | Notes: Line 1 Line 2"
        );
    }

    #[test]
    fn parses_tsv_and_preserves_unquoted_internal_quotes() {
        let tsv = "Key\tValue\tUnit\nlatency_p99\t14.2\tms\nquote_note\t5\" display\ttext\n";
        let text = extract_tsv_text(tsv).expect("valid tsv");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "Key | Value | Unit");
        assert_eq!(lines[1], "Key: latency_p99 | Value: 14.2 | Unit: ms");
        assert_eq!(
            lines[2],
            "Key: quote_note | Value: 5\" display | Unit: text"
        );
    }

    #[test]
    fn handles_headerless_numeric_rows_and_enforces_limits() {
        let numeric = "10,20,30\n40,50,60\n";
        let text = extract_csv_text(numeric).expect("numeric csv");
        assert_eq!(text, "10 | 20 | 30\n40 | 50 | 60");

        let too_many_cols = "a,".repeat(MAX_CSV_COLUMNS + 5);
        assert_eq!(
            extract_csv_text(&too_many_cols),
            Err(ExtractError::TooLarge)
        );

        let too_many_rows = "a,b\n".repeat(MAX_CSV_ROWS + 5);
        assert_eq!(
            extract_csv_text(&too_many_rows),
            Err(ExtractError::TooLarge)
        );

        let huge = "x".repeat(MAX_TEXT_FORMAT_INPUT_BYTES + 16);
        assert_eq!(extract_csv_text(&huge), Err(ExtractError::TooLarge));
        assert_eq!(extract_csv_text("   \n,\n"), Err(ExtractError::NoText));
    }

    #[test]
    fn streams_oversized_comma_heavy_csv_and_terminates_early_at_max_text_bytes() {
        // Build a comma-heavy CSV whose total row count exceeds MAX_CSV_ROWS while staying
        // under MAX_TEXT_FORMAT_INPUT_BYTES. Because streaming stops once max_text_bytes is
        // reached, we never parse or materialize the remaining rows.
        let mut many_rows = String::from("ColA,ColB\n");
        for _ in 0..(MAX_CSV_ROWS + 200) {
            many_rows.push_str("v1,v2\n");
        }
        assert!(many_rows.len() <= MAX_TEXT_FORMAT_INPUT_BYTES);
        let bounded = extract_delimited_text(&many_rows, ',', 128).expect("early bounded stop");
        assert!(bounded.len() <= 128);
        assert!(bounded.starts_with("ColA | ColB\nColA: v1 | ColB: v2"));

        // Wide comma-heavy empty-cell CSV (~4 MiB of empty cells) streams in bounded memory
        // without allocating a full Vec<Vec<String>> matrix.
        let wide_empty_row = format!("{}\n", ",".repeat(MAX_CSV_COLUMNS - 2));
        let wide_empty_csv = wide_empty_row.repeat(4_000);
        assert!(wide_empty_csv.len() <= MAX_TEXT_FORMAT_INPUT_BYTES);
        assert_eq!(
            extract_delimited_text(&wide_empty_csv, ',', 256),
            Err(ExtractError::NoText)
        );

        // Wide comma-heavy populated CSV (sparse row 0 has <50% populated headers -> plain rows)
        // stops early right at max_text_bytes.
        let mut wide_populated = format!("h0,h1,{}\n", ",".repeat(MAX_CSV_COLUMNS - 4));
        let data_row = format!("x,y,{}\n", ",".repeat(MAX_CSV_COLUMNS - 4));
        for _ in 0..2_000 {
            wide_populated.push_str(&data_row);
        }
        let clipped = extract_delimited_text(&wide_populated, ',', 64).expect("clipped wide csv");
        assert!(clipped.len() <= 64);
        assert!(
            clipped.starts_with("h0 | h1\nx | y\nx | y"),
            "got:\n{clipped}"
        );
    }
}
