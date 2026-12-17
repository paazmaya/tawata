//! Shared utilities for file I/O, output directory preparation, Markdown image
//! link rewriting, Markdown-aware text cleanup, and OXC Markdown formatting.

use anyhow::{Context, Result};
use log::debug;
use oxc_allocator::Allocator;
use oxc_formatter_markdown::MarkdownFormatOptions;
use regex::Regex;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Matches three or more single alphabetic characters separated by single spaces (e.g. "w o r d").
/// Requiring at least three letters avoids merging valid two-word sequences like "I a" or "a b".
static SPACED_WORDS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?P<word>\b\p{Alphabetic}(?: \p{Alphabetic}){2,}\b)").unwrap());

static MULTI_SPACE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" {2,}").unwrap());

static MARKDOWN_IMAGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(!\[[^\]]*\])\(([^)]+)\)").unwrap());

/// Checks whether a given file extension corresponds to a supported ebook format.
pub fn is_supported_ebook_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "epub" | "mobi" | "azw3" | "azw" | "kfx" | "djvu" | "djv"
    )
}

/// Checks whether a given filename has a recognized image extension.
pub fn is_image_filename(filename: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".png")
        || lower.ends_with(".webp")
        || lower.ends_with(".gif")
        || lower.ends_with(".svg")
}

/// Normalizes an internal archive asset path by converting backslashes to forward slashes
/// and stripping leading `./` or `/` prefixes.
pub fn normalize_asset_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let mut trimmed = replaced.as_str();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    trimmed.trim_start_matches('/').to_string()
}

/// Returns `true` if a link destination is an external or data URL that should not be rewritten.
fn is_external_or_data_url(dest: &str) -> bool {
    let lower = dest.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("data:")
        || lower.starts_with("//")
}

/// Splits a Markdown link destination into `(url, optional_title_suffix)`.
fn split_markdown_destination(dest: &str) -> (&str, &str) {
    let trimmed = dest.trim();
    for (idx, ch) in trimmed.char_indices() {
        if ch.is_ascii_whitespace() {
            let rest = &trimmed[idx..];
            let rest_trimmed = rest.trim_start();
            if rest_trimmed.starts_with('"') || rest_trimmed.starts_with('\'') {
                return (&trimmed[..idx], rest);
            }
        }
    }
    (trimmed, "")
}

/// Rewrites markdown image references (e.g. `![alt](path/to/img.png)`)
/// to point to the local images directory prefix (e.g. `./images/img.png`).
///
/// External URLs (`http://`, `https://`, `data:`) are left untouched.
#[cfg(test)]
pub fn rewrite_markdown_image_links(markdown: &str, img_dir_prefix: &str) -> String {
    rewrite_markdown_image_links_with_map(markdown, img_dir_prefix, &HashMap::new())
}

/// Rewrites markdown image references using an explicit `asset_map` from normalized
/// archive path to extracted filename, falling back to the image basename when not found
/// in the map. External URLs (`http://`, `https://`, `data:`) are left untouched.
pub fn rewrite_markdown_image_links_with_map(
    markdown: &str,
    img_dir_prefix: &str,
    asset_map: &HashMap<String, String>,
) -> String {
    let prefix = img_dir_prefix.trim_end_matches('/');
    MARKDOWN_IMAGE_RE
        .replace_all(markdown, |caps: &regex::Captures| {
            let alt_part = caps.get(1).unwrap().as_str();
            let raw_dest = caps.get(2).unwrap().as_str();
            let (url_part, title_suffix) = split_markdown_destination(raw_dest);

            if is_external_or_data_url(url_part) {
                return caps.get(0).unwrap().as_str().to_string();
            }

            let path_without_query = url_part.split(['?', '#']).next().unwrap_or(url_part);
            let normalized = normalize_asset_path(path_without_query);

            if let Some(mapped) = asset_map.get(&normalized) {
                return format!("{}({}/{}{})", alt_part, prefix, mapped, title_suffix);
            }

            let filename = normalized.rsplit('/').next().unwrap_or(normalized.as_str());

            if let Some(mapped) = asset_map.get(filename) {
                return format!("{}({}/{}{})", alt_part, prefix, mapped, title_suffix);
            }

            if is_image_filename(filename) {
                format!("{}({}/{}{})", alt_part, prefix, filename, title_suffix)
            } else {
                caps.get(0).unwrap().as_str().to_string()
            }
        })
        .into_owned()
}

/// Applies `transform` only to segments outside inline backtick code spans.
fn transform_outside_inline_code<F>(line: &str, mut transform: F) -> String
where
    F: FnMut(&str) -> String,
{
    if !line.contains('`') {
        return transform(line);
    }

    let mut result = String::with_capacity(line.len());
    let mut last_idx = 0;
    let mut in_code = false;

    for (idx, ch) in line.char_indices() {
        if ch == '`' {
            if !in_code {
                result.push_str(&transform(&line[last_idx..idx]));
                last_idx = idx;
                in_code = true;
            } else {
                result.push_str(&line[last_idx..=idx]);
                last_idx = idx + 1;
                in_code = false;
            }
        }
    }

    if in_code {
        result.push_str(&line[last_idx..]);
    } else if last_idx < line.len() {
        result.push_str(&transform(&line[last_idx..]));
    }

    result
}

/// Checks if a trimmed line opens or closes a Markdown fenced code block.
fn is_fence_delimiter(trimmed: &str) -> bool {
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

/// Reconstructs words broken apart by spaces (e.g. "w o r d" -> "word")
/// while skipping fenced code blocks and inline code spans.
pub fn clean_spaced_words(text: &str) -> String {
    let mut in_fence = false;
    let mut out = String::with_capacity(text.len());

    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if is_fence_delimiter(line.trim_start()) {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence {
            out.push_str(line);
            continue;
        }

        let cleaned = transform_outside_inline_code(line, |segment| {
            SPACED_WORDS_RE
                .replace_all(segment, |caps: &regex::Captures| {
                    caps.name("word").unwrap().as_str().replace(' ', "")
                })
                .into_owned()
        });
        out.push_str(&cleaned);
    }

    out
}

/// Collapses sequences of two or more spaces into a single space while preserving
/// fenced code blocks, inline code spans, leading line indentation, and trailing
/// two-space Markdown hard line breaks.
pub fn collapse_whitespace(text: &str) -> String {
    let mut in_fence = false;
    let lines: Vec<&str> = text.split('\n').collect();
    let line_count = lines.len();
    let mut out = String::with_capacity(text.len());

    for (idx, line) in lines.into_iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let trimmed_start = line.trim_start_matches(' ');
        if is_fence_delimiter(trimmed_start.trim_start()) {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence || trimmed_start.is_empty() {
            out.push_str(line);
            continue;
        }

        let leading_len = line.len() - trimmed_start.len();
        let leading = &line[..leading_len];

        // Preserve a two-space hard line break when a non-final line ends with >= 2 spaces.
        let has_hard_break = idx + 1 < line_count && trimmed_start.ends_with("  ");
        let body = if has_hard_break {
            trimmed_start.trim_end_matches(' ')
        } else {
            trimmed_start
        };

        let collapsed_body = transform_outside_inline_code(body, |segment| {
            MULTI_SPACE_RE.replace_all(segment, " ").into_owned()
        });

        out.push_str(leading);
        out.push_str(&collapsed_body);
        if has_hard_break {
            out.push_str("  ");
        }
    }

    out
}

/// Applies Markdown-aware autocorrect formatting along with spaced-word and whitespace cleanups.
pub fn apply_autocorrect(text: &str) -> String {
    let formatted = autocorrect::format_for(text, "markdown");
    let cleaned_words = clean_spaced_words(&formatted.out);
    collapse_whitespace(&cleaned_words)
}

/// Formats a page or chapter filename, such as "chapter_001.md" or "page_042.md".
pub fn format_page_filename(prefix: &str, index: usize) -> String {
    format!("{}_{:03}.md", prefix, index)
}

/// Reads an input ebook fully into memory. The file is only ever opened read-only
/// and is never held open or memory-mapped afterwards, so it cannot be modified.
///
/// # Errors
///
/// Returns an error if the file does not exist or cannot be read.
pub fn read_input_file(path: &Path) -> Result<Vec<u8>> {
    debug!("Reading input file into memory: {:?}", path);
    fs::read(path).with_context(|| format!("Failed to read input file: {:?}", path))
}

/// Determines the output directory path alongside the source file.
pub fn determine_output_dir(input_path: &Path) -> PathBuf {
    let file_stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let parent = input_path.parent().unwrap_or_else(|| Path::new("."));
    parent.join(file_stem)
}

/// Creates the output directory and optionally an "images" directory within it.
///
/// # Errors
///
/// Returns an error if the target output directory collides with the input file
/// or an existing regular file, or if directory creation fails.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn prepare_output_dirs(
    input_path: &Path,
    need_images: bool,
) -> Result<(PathBuf, Option<PathBuf>)> {
    let out_dir = determine_output_dir(input_path);
    if out_dir == input_path || out_dir.is_file() {
        anyhow::bail!(
            "Refusing to use an existing file as output directory: {:?}",
            out_dir
        );
    }
    if !out_dir.exists() {
        debug!("Creating output directory: {:?}", out_dir);
        fs::create_dir_all(&out_dir)
            .with_context(|| format!("Failed to create output directory: {:?}", out_dir))?;
    }

    let img_dir = if need_images {
        let dir = out_dir.join("images");
        if !dir.exists() {
            debug!("Creating images directory: {:?}", dir);
            fs::create_dir_all(&dir)
                .with_context(|| format!("Failed to create images directory: {:?}", dir))?;
        }
        Some(dir)
    } else {
        None
    };

    Ok((out_dir, img_dir))
}

/// Prepares markdown text by optionally applying autocorrect.
pub fn prepare_markdown_content(content: &str, autocorrect: bool) -> String {
    if autocorrect {
        apply_autocorrect(content)
    } else {
        content.to_string()
    }
}

/// Formats markdown text in-process with the `oxc_formatter_markdown` crate.
///
/// # Errors
///
/// Returns an error if parsing or printing the Markdown document fails.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn format_with_oxfmt(content: &str) -> Result<String> {
    let allocator = Allocator::new();
    let formatted =
        oxc_formatter_markdown::format(&allocator, content, MarkdownFormatOptions::default())
            .map_err(|e| anyhow::anyhow!("Markdown formatting failed: {}", e.render()))?;

    let printed = formatted
        .print()
        .map_err(|e| anyhow::anyhow!("Markdown printing failed: {:?}", e))?;
    Ok(printed.into_code())
}

/// Writes markdown content to `{out_dir}/{prefix}_{index:03}.md`, applying autocorrect
/// and oxfmt formatting if requested.
///
/// # Errors
///
/// Returns an error if writing the output file fails.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn save_markdown_page(
    out_dir: &Path,
    prefix: &str,
    index: usize,
    content: &str,
    autocorrect: bool,
    oxfmt: bool,
) -> Result<PathBuf> {
    save_markdown_file(
        out_dir,
        &format_page_filename(prefix, index),
        content,
        autocorrect,
        oxfmt,
    )
}

/// Writes markdown content to `{out_dir}/{filename}`, applying autocorrect
/// and oxfmt formatting if requested.
///
/// # Errors
///
/// Returns an error if writing the output file fails.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn save_markdown_file(
    out_dir: &Path,
    filename: &str,
    content: &str,
    autocorrect: bool,
    oxfmt: bool,
) -> Result<PathBuf> {
    let mut prepared = prepare_markdown_content(content, autocorrect);
    if oxfmt {
        if let Ok(formatted) = format_with_oxfmt(&prepared) {
            prepared = formatted;
        }
    }
    let md_file = out_dir.join(filename);
    debug!("Writing markdown file: {:?}", md_file);

    fs::write(&md_file, prepared)
        .with_context(|| format!("Failed to write markdown file: {:?}", md_file))?;

    Ok(md_file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn test_is_supported_ebook_ext() {
        assert!(is_supported_ebook_ext("epub"));
        assert!(is_supported_ebook_ext("EPUB"));
        assert!(is_supported_ebook_ext("mobi"));
        assert!(is_supported_ebook_ext("MOBI"));
        assert!(is_supported_ebook_ext("djvu"));
        assert!(is_supported_ebook_ext("DJV"));
        assert!(!is_supported_ebook_ext("docx"));
        assert!(!is_supported_ebook_ext("txt"));
        assert!(!is_supported_ebook_ext(""));
    }

    #[test]
    fn test_is_image_filename() {
        assert!(is_image_filename("photo.jpg"));
        assert!(is_image_filename("photo.JPEG"));
        assert!(is_image_filename("cover.png"));
        assert!(is_image_filename("art.webp"));
        assert!(is_image_filename("anim.gif"));
        assert!(is_image_filename("vector.svg"));
        assert!(!is_image_filename("document.docx"));
        assert!(!is_image_filename("chapter.html"));
        assert!(!is_image_filename("notes.txt"));
    }

    #[test]
    fn test_rewrite_markdown_image_links() {
        let input = "Here is an image: ![Cover](OEBPS/images/cover.jpg)\nAnd another: ![Diagram](assets/diag.png)\nAnd non-image: [Doc](files/doc.txt)";
        let rewritten = rewrite_markdown_image_links(input, "./images");
        assert_eq!(
            rewritten,
            "Here is an image: ![Cover](./images/cover.jpg)\nAnd another: ![Diagram](./images/diag.png)\nAnd non-image: [Doc](files/doc.txt)"
        );

        // Windows style backslashes
        let win_input = "![Alt text](folder\\sub\\photo.webp)";
        let win_rewritten = rewrite_markdown_image_links(win_input, "./images");
        assert_eq!(win_rewritten, "![Alt text](./images/photo.webp)");
    }

    #[test]
    fn test_rewrite_markdown_image_links_leaves_non_images() {
        let input = "![Not an image](assets/data.json)";
        assert_eq!(rewrite_markdown_image_links(input, "./images"), input);
    }

    #[test]
    fn test_rewrite_markdown_image_links_external_and_titles_and_map() {
        let input = "![Remote](https://example.com/path/pic.png)\n![Data](data:image/png;base64,AAAA)\n![WithQuery](OEBPS/img/cover.jpg?v=1#top \"Cover Title\")";
        let rewritten = rewrite_markdown_image_links(input, "./images");
        assert_eq!(
            rewritten,
            "![Remote](https://example.com/path/pic.png)\n![Data](data:image/png;base64,AAAA)\n![WithQuery](./images/cover.jpg \"Cover Title\")"
        );

        let mut map = HashMap::new();
        map.insert("ch1/fig.png".to_string(), "fig.png".to_string());
        map.insert("ch2/fig.png".to_string(), "fig_1.png".to_string());
        map.insert("only_base.png".to_string(), "mapped_base.png".to_string());

        let mapped_input =
            "![First](ch1/fig.png)\n![Second](./ch2/fig.png)\n![Third](deep/sub/only_base.png)";
        let mapped_out = rewrite_markdown_image_links_with_map(mapped_input, "./images", &map);
        assert_eq!(
            mapped_out,
            "![First](./images/fig.png)\n![Second](./images/fig_1.png)\n![Third](./images/mapped_base.png)"
        );
    }

    #[test]
    fn test_split_markdown_destination_supports_titles_and_whitespace() {
        assert_eq!(
            split_markdown_destination(" image.png  'Title' "),
            ("image.png", "  'Title'")
        );
        assert_eq!(
            split_markdown_destination("image.png \"Title\""),
            ("image.png", " \"Title\"")
        );
        assert_eq!(split_markdown_destination("image.png"), ("image.png", ""));
    }

    #[test]
    fn test_clean_spaced_words() {
        assert_eq!(clean_spaced_words("w o r d"), "word");
        assert_eq!(
            clean_spaced_words("Spaced w o r d here"),
            "Spaced word here"
        );
        assert_eq!(
            clean_spaced_words("Normal text stays normal"),
            "Normal text stays normal"
        );
        // Short 2-letter sequences like "I a" or "a b" and digits should not be merged
        assert_eq!(
            clean_spaced_words("I a student in a b test 1 2 3"),
            "I a student in a b test 1 2 3"
        );
        // Inline code, unclosed backticks, and fenced code blocks should not be modified
        let with_code =
            "Text `w o r d` and:\n```\nc o d e\n```\nafter h e r e and `u n c l o s e d";
        assert_eq!(
            clean_spaced_words(with_code),
            "Text `w o r d` and:\n```\nc o d e\n```\nafter here and `u n c l o s e d"
        );
    }

    #[test]
    fn test_collapse_whitespace() {
        assert_eq!(collapse_whitespace("Hello    world!"), "Hello world!");
        assert_eq!(
            collapse_whitespace("No  extra   spaces    here"),
            "No extra spaces here"
        );
        assert_eq!(collapse_whitespace("Single space"), "Single space");
        // Preserve leading indentation and trailing 2-space hard line breaks
        let md = "  - Nested   item  \n    continued   line\n```\n  indented    code\n```";
        assert_eq!(
            collapse_whitespace(md),
            "  - Nested item  \n    continued line\n```\n  indented    code\n```"
        );
    }

    #[test]
    fn test_format_page_filename() {
        assert_eq!(format_page_filename("chapter", 1), "chapter_001.md");
        assert_eq!(format_page_filename("chapter", 42), "chapter_042.md");
        assert_eq!(format_page_filename("page", 123), "page_123.md");
    }

    #[test]
    fn test_determine_output_dir() {
        assert_eq!(
            determine_output_dir(Path::new("books/novel.epub")),
            Path::new("books/novel")
        );
        assert_eq!(
            determine_output_dir(Path::new("sample.mobi")),
            Path::new("sample")
        );
    }

    #[test]
    fn test_prepare_markdown_content() {
        let raw = "Hello    world!";
        let without_ac = prepare_markdown_content(raw, false);
        assert_eq!(without_ac, raw);

        let with_ac = prepare_markdown_content("Hello    w o r l d!", true);
        assert!(with_ac.contains("world"));
        assert!(!with_ac.contains("    "));
    }

    #[test]
    fn test_format_with_oxfmt() {
        assert_eq!(format_with_oxfmt("#  Title").unwrap(), "# Title\n");
    }

    #[test]
    fn test_save_markdown_file_with_oxfmt() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("tawata_fmt_test_{}", nanos));
        fs::create_dir_all(&temp_dir).unwrap();

        let written = save_markdown_file(&temp_dir, "book.md", "#  Book", false, true).unwrap();
        assert_eq!(fs::read_to_string(&written).unwrap(), "# Book\n");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_apply_autocorrect() {
        let out = apply_autocorrect("Hello    w o r l d");
        assert_eq!(out, "Hello world");
    }

    #[test]
    fn test_is_supported_ebook_ext_kindle_formats() {
        for ext in ["azw3", "AZW", "kfx"] {
            assert!(is_supported_ebook_ext(ext));
        }
    }

    #[test]
    fn test_save_markdown_file() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("tawata_file_test_{}", nanos));
        fs::create_dir_all(&temp_dir).unwrap();

        let written = save_markdown_file(&temp_dir, "book.md", "# Book", false, false).unwrap();
        assert_eq!(written.file_name().unwrap(), "book.md");
        assert_eq!(fs::read_to_string(&written).unwrap(), "# Book");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_read_input_file_is_read_only() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("tawata_read_test_{}", nanos));
        fs::create_dir_all(&temp_dir).unwrap();
        let file = temp_dir.join("book.epub");
        fs::write(&file, b"data").unwrap();

        let mut perms = fs::metadata(&file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&file, perms).unwrap();

        assert_eq!(read_input_file(&file).unwrap(), b"data");
        assert!(read_input_file(&temp_dir.join("missing.epub")).is_err());

        let mut perms = fs::metadata(&file).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(&file, perms).unwrap();
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_prepare_output_dirs_refuses_input_path() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("tawata_guard_test_{}", nanos));
        fs::create_dir_all(&temp_dir).unwrap();
        let no_ext = temp_dir.join("book");
        fs::write(&no_ext, b"data").unwrap();

        assert!(prepare_output_dirs(&no_ext, false).is_err());
        assert_eq!(fs::read(&no_ext).unwrap(), b"data");

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_prepare_output_dirs_and_save_page() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("tawata_test_{}", nanos));
        let fake_input = temp_dir.join("test_book.epub");

        let (out_dir, img_dir) = prepare_output_dirs(&fake_input, true).unwrap();
        assert!(out_dir.exists());
        assert!(img_dir.unwrap().exists());

        let written_file = save_markdown_page(
            &out_dir,
            "chapter",
            1,
            "# Chapter 1\n\nContent here.",
            false,
            false,
        )
        .unwrap();

        assert!(written_file.exists());
        let read_back = fs::read_to_string(&written_file).unwrap();
        assert_eq!(read_back, "# Chapter 1\n\nContent here.");

        // Cleanup test directory
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_save_markdown_reports_write_failure() {
        let root = std::env::temp_dir().join(format!("tawata_write_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let blocking_file = root.join("not-a-directory");
        fs::write(&blocking_file, b"x").unwrap();

        let error = save_markdown_file(&blocking_file, "out.md", "text", false, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Failed to write markdown file"));
        let _ = fs::remove_dir_all(&root);
    }
}
