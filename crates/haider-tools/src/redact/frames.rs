//! Only complete diagnostic frames distinguish source components from URL
//! paths or printed arguments. These ranges never suppress credential scans.
use super::{frame_dictionary_word, source_segment_words};
use regex::Regex;
use std::{ops::Range, sync::LazyLock};

/// Offsets in the current scan text. Recompute them after replacing spans.
pub struct SourceFrame {
    pub symbol: Range<usize>,
    pub location: Range<usize>,
    pub swift_labels: bool,
}

impl SourceFrame {
    /// Only a whole dictionary component can bypass a second, context-free
    /// entropy check. Its neighbours were checked during frame recognition.
    pub fn dictionary_component(&self, text: &str, range: Range<usize>) -> bool {
        self.symbol.contains(&range.start)
            && range.end <= self.symbol.end
            && text.get(range).is_some_and(frame_dictionary_word)
    }

    pub fn contains(&self, offset: usize) -> bool {
        self.symbol.contains(&offset) || self.location.contains(&offset)
    }
}

static JDK_MODULES: LazyLock<Vec<&'static str>> =
    LazyLock::new(|| include_str!("jdk_modules.txt").lines().collect());

/// A line and an optional column, with no trailing URL or request syntax.
pub fn source_location(value: &str) -> Option<&str> {
    let (path, line) = value.rsplit_once(':')?;
    let decimal = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !decimal(line) {
        return None;
    }
    let file = path
        .rsplit_once(':')
        .filter(|(_, n)| decimal(n))
        .map_or(path, |(file, _)| file);
    let file = if file.as_bytes().get(1) == Some(&b':') && file.as_bytes()[0].is_ascii_alphabetic()
    {
        &file[2..]
    } else {
        file
    };
    let (_, extension) = file.rsplit_once('.')?;
    (!file.contains("//")
        && file.chars().all(|c| {
            unicode_ident::is_xid_continue(c) || matches!(c, '/' | '\\' | '.' | '-' | '$')
        })
        && SOURCE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()))
    .then_some(file)
}

fn readable_components(value: &str) -> bool {
    value.len() <= 128
        && value
            .split(['.', '/', '\\', '$', '-', '#', ':'])
            .filter(|s| !s.is_empty())
            .all(|part| source_segment_words(part, true).is_some())
}

/// A dotted directory inside a source path can look like a bare host.
/// Require path evidence before that directory and validate the entire
/// location. A host alone, a scheme or an attached query cannot qualify.
pub fn inside_source_path(text: &str, candidate: Range<usize>) -> bool {
    let Some(prefix) = text.get(..candidate.start) else {
        return false;
    };
    if !prefix.ends_with('/') {
        return false;
    }
    let start = prefix
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace() || matches!(ch, '(' | '[' | '{' | '\'' | '"' | '`'))
        .map_or(0, |(i, c)| i + c.len_utf8());
    text.get(start..candidate.end)
        .and_then(|path| source_location(path.trim_end_matches([')', ']', '}', ',', ';', '.'])))
        .is_some_and(readable_components)
}

fn valid_symbol(symbol: &str) -> bool {
    let method = symbol.strip_suffix(".<init>").unwrap_or(symbol);
    symbol.len() <= 128
        && !method.contains("//")
        && !method.contains("..")
        && !method.starts_with(['/', '.'])
        && !method.ends_with(['/', '.'])
        && readable_components(method)
}

#[allow(clippy::expect_used)]
static FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\bat[ \t]+(?P<symbol>[\p{XID_Continue}.$/#-]+(?:\.<init>)?)",
        r"(?P<labels>\((?:[\p{XID_Start}_]\p{XID_Continue}*:)+\))?",
        r"[ \t]*\((?P<location>[^()\r\n]+)\)"
    ))
    .expect("stack frame")
});

/// Parse a complete frame before choosing between source, URL and request
/// syntax. A Swift argument list consists entirely of labels, with no values.
pub fn source_frames(text: &str) -> impl Iterator<Item = SourceFrame> + '_ {
    FRAME.captures_iter(text).filter_map(|caps| {
        let whole = caps.get(0)?;
        let symbol = caps.name("symbol")?;
        let location = caps.name("location")?;
        let labels = caps.name("labels");
        let swift_labels = labels.is_some();
        if let Some(labels) = labels {
            let names = &labels.as_str()[1..labels.len() - 1];
            if !readable_components(names) {
                return None;
            }
        }
        if text[..whole.start()].ends_with(|ch: char| !ch.is_whitespace())
            || text[whole.end()..]
                .trim_start_matches([')', ']', '}', ',', ';', '.', '\'', '"', '`'])
                .starts_with(|ch: char| !ch.is_whitespace())
            || !valid_symbol(symbol.as_str())
        {
            return None;
        }
        if matches!(location.as_str(), "Native Method" | "Unknown Source") {
            let (module, method) = symbol.as_str().split_once('/')?;
            if swift_labels || !method.contains('.') || JDK_MODULES.binary_search(&module).is_err()
            {
                return None;
            }
        } else {
            let file = source_location(location.as_str())?;
            if !readable_components(file) || (swift_labels && !file.ends_with(".swift")) {
                return None;
            }
        }
        Some(SourceFrame {
            symbol: symbol.range(),
            location: location.range(),
            swift_labels,
        })
    })
}

/// Diagnostic file suffixes shared with the spoken-address grammar.
pub const SOURCE_EXTENSIONS: &[&str] = &[
    // Native artifacts are filenames even after contact or owner cues.
    "exe",
    "dll",
    "so",
    "dylib",
    "lib",
    "a",
    "o",
    "obj",
    "pdb",
    "dwp",
    "rlib",
    "rmeta",
    "wasm",
    "class",
    "map",
    "py",
    "js",
    "mjs",
    "cjs",
    "ts",
    "tsx",
    "jsx",
    "rs",
    "go",
    "java",
    "kt",
    "kts",
    "rb",
    "php",
    "c",
    "cc",
    "cpp",
    "h",
    "hpp",
    "cs",
    "swift",
    "scala",
    "yaml",
    "yml",
    "json",
    "toml",
    "ini",
    "cfg",
    "conf",
    "xml",
    "html",
    "css",
    "md",
    "txt",
    "log",
    "lock",
    "sh",
    "ps1",
    "bat",
    "gradle",
    "properties",
    "env",
    "sql",
    "proto",
    "pdf",
    "csv",
    "zip",
    "gz",
    "tar",
    "jpg",
    "jpeg",
    "png",
    "gif",
    "webp",
    "doc",
    "docx",
    "xls",
    "xlsx",
    "ppt",
    "pptx",
    "wav",
    "mp3",
];
