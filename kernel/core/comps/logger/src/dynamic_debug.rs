// SPDX-License-Identifier: MPL-2.0

//! Dynamic-debug selection and transactional rule management.

use alloc::{boxed::Box, collections::BTreeMap, string::String, vec::Vec};

use ostd::{
    log::{
        Level, LevelFilter,
        dynamic_debug::{self, Descriptor, Update, UpdateError},
    },
    sync::Mutex,
};

/// Maximum size of a single control request in bytes.
pub const MAX_COMMAND_BYTES: usize = 4096;
const MAX_RULES: usize = 1024;

/// Errors reported by the dynamic-debug control interface.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ControlError {
    /// Invalid command, selector or range.
    InvalidInput,
    /// A request or rule limit was exceeded.
    LimitExceeded,
    /// The requested rule does not exist.
    RuleNotFound,
    /// The OSTD update failed without committing the requested rule change.
    Update(UpdateError),
}

impl From<UpdateError> for ControlError {
    fn from(error: UpdateError) -> Self {
        Self::Update(error)
    }
}

/// Consistent copies of the committed rules and site states.
pub struct Snapshot {
    /// Rules in precedence order, with later entries taking priority.
    pub rules: Vec<Rule>,
    /// Sites sorted by their source metadata.
    pub sites: Vec<SiteState>,
}

/// A committed rule, identified by a monotonically allocated ID.
#[derive(Clone)]
pub struct Rule {
    /// ID accepted by the delete command.
    pub id: u64,
    /// Normalized command that can be replayed.
    pub command: String,
    selector: Selector,
    enabled: bool,
}

/// A snapshot of one logical call site's state.
pub struct SiteState {
    /// Stable source metadata for display and selection.
    pub descriptor: &'static Descriptor,
    /// Effective enabled state at snapshot time.
    pub enabled: bool,
}

#[derive(Clone)]
struct Selector {
    file: Option<FileSelector>,
    module: Option<String>,
    function: Option<String>,
}

impl Selector {
    fn matches(&self, site: &Descriptor) -> bool {
        self.file.as_ref().is_none_or(|file| {
            glob(&file.pattern, site.file())
                && file
                    .lines
                    .is_none_or(|(start, end)| (start..=end).contains(&site.line()))
        }) && self
            .module
            .as_ref()
            .is_none_or(|pattern| glob(pattern, site.module()))
            && self
                .function
                .as_ref()
                .is_none_or(|pattern| glob(pattern, site.func()))
    }
}

#[derive(Clone)]
struct FileSelector {
    pattern: String,
    lines: Option<(u32, u32)>,
}

/// Immutable indexes for selecting debug sites by source metadata.
struct DynamicDebug {
    sites: Box<[&'static Descriptor]>,
    files: SiteIndex,
    modules: SiteIndex,
    functions: SiteIndex,
}

type SiteIndex = BTreeMap<&'static str, Vec<SiteId>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SiteId(usize);

impl DynamicDebug {
    fn new() -> Self {
        let mut sites = Vec::with_capacity(dynamic_debug::descriptors().count());
        sites.extend(dynamic_debug::descriptors());
        let build_index = |key: fn(&Descriptor) -> &'static str| {
            let mut index = SiteIndex::new();
            for (i, site) in sites.iter().enumerate() {
                index.entry(key(site)).or_default().push(SiteId(i));
            }
            index
        };
        Self {
            files: build_index(Descriptor::file),
            modules: build_index(Descriptor::module),
            functions: build_index(Descriptor::func),
            sites: sites.into_boxed_slice(),
        }
    }

    fn matching(&self, selector: &Selector) -> Vec<SiteId> {
        let mut candidates: Option<&[SiteId]> = None;
        let indexes = [
            (
                selector.file.as_ref().map(|file| &file.pattern),
                &self.files,
            ),
            (selector.module.as_ref(), &self.modules),
            (selector.function.as_ref(), &self.functions),
        ];
        for (pattern, index) in indexes {
            if let Some(pattern) = pattern.filter(|pattern| !pattern.contains(['*', '?'])) {
                let entries = index.get(pattern.as_str()).map_or(&[][..], Vec::as_slice);
                if candidates.is_none_or(|old| entries.len() < old.len()) {
                    candidates = Some(entries);
                }
            }
        }
        if let Some(candidates) = candidates {
            return candidates
                .iter()
                .copied()
                .filter(|&index| selector.matches(self.sites[index.0]))
                .collect();
        }

        // With only wildcards, search the index with the fewest distinct keys.
        let indexed = indexes
            .into_iter()
            .filter_map(|(pattern, index)| Some((pattern?, index)))
            .min_by_key(|(_, index)| index.len());
        if let Some((pattern, index)) = indexed {
            return index
                .iter()
                .filter(|(key, _)| glob(pattern, key))
                .flat_map(|(_, entries)| entries.iter().copied())
                .filter(|id| selector.matches(self.sites[id.0]))
                .collect();
        }
        (0..self.sites.len()).map(SiteId).collect()
    }
}

static DYNAMIC_DEBUG: spin::Once<DynamicDebug> = spin::Once::new();

fn catalog() -> &'static DynamicDebug {
    DYNAMIC_DEBUG.call_once(DynamicDebug::new)
}

struct State {
    rules: Vec<Rule>,
    next_id: u64,
}
// Lock order: logger STATE -> OSTD CONTROL -> code_patch writer.
// Patching can sleep, so neither policy lock may disable preemption.
static STATE: Mutex<State> = Mutex::new(State {
    rules: Vec::new(),
    next_id: 1,
});

enum Command {
    Add(Selector, bool, String),
    Delete(u64),
    Clear,
}

struct Token {
    value: String,
    quoted: bool,
}

// Accept clear, delete ID, or unique selector/value pairs followed by +p or -p.
// Only values may be quoted. Resolve line after parsing so file can appear in either order.
fn parse(command: &str) -> Result<Command, ControlError> {
    let tokens = tokenize(command)?;
    if tokens.len() == 1 && tokens[0].value == "clear" && !tokens[0].quoted {
        return Ok(Command::Clear);
    }
    if tokens.len() == 2 && !tokens[0].quoted && tokens[0].value == "delete" && !tokens[1].quoted {
        return Ok(Command::Delete(
            tokens[1]
                .value
                .parse()
                .map_err(|_| ControlError::InvalidInput)?,
        ));
    }
    let (action, selectors) = tokens.split_last().ok_or(ControlError::InvalidInput)?;
    if action.quoted {
        return Err(ControlError::InvalidInput);
    }
    let enabled = match action.value.as_str() {
        "+p" => true,
        "-p" => false,
        _ => return Err(ControlError::InvalidInput),
    };
    if selectors.len() % 2 != 0 {
        return Err(ControlError::InvalidInput);
    }
    let mut file = None;
    let mut lines = None;
    let mut selector = Selector {
        file: None,
        module: None,
        function: None,
    };
    for pair in selectors.as_chunks::<2>().0 {
        if pair[0].quoted {
            return Err(ControlError::InvalidInput);
        }
        let field = match pair[0].value.as_str() {
            "file" => &mut file,
            "module" => &mut selector.module,
            "func" => &mut selector.function,
            "line" => {
                if lines.is_some() {
                    return Err(ControlError::InvalidInput);
                }
                let (start, end) = pair[1]
                    .value
                    .split_once('-')
                    .unwrap_or((pair[1].value.as_str(), pair[1].value.as_str()));
                let start: u32 = start.parse().map_err(|_| ControlError::InvalidInput)?;
                let end: u32 = end.parse().map_err(|_| ControlError::InvalidInput)?;
                if start == 0 || start > end {
                    return Err(ControlError::InvalidInput);
                }
                lines = Some((start, end));
                continue;
            }
            _ => return Err(ControlError::InvalidInput),
        };
        if field.is_some() {
            return Err(ControlError::InvalidInput);
        }
        *field = Some(pair[1].value.clone());
    }
    if let Some(pattern) = file {
        selector.file = Some(FileSelector { pattern, lines });
    } else if lines.is_some() {
        return Err(ControlError::InvalidInput);
    }
    let words: Vec<_> = tokens.iter().map(|token| token.value.clone()).collect();
    Ok(Command::Add(selector, enabled, normalize_command(&words)))
}

fn tokenize(command: &str) -> Result<Vec<Token>, ControlError> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut started = false;
    let mut token_quoted = false;
    let mut token_unquoted = false;
    for character in command.chars() {
        if escaped {
            match character {
                'n' => word.push('\n'),
                'r' => word.push('\r'),
                't' => word.push('\t'),
                '"' | '\\' => word.push(character),
                _ => {
                    word.push('\\');
                    word.push(character);
                }
            }
            escaped = false;
            started = true;
        } else if quoted && character == '\\' {
            escaped = true;
        } else if character == '"' {
            if !quoted && (token_unquoted || token_quoted) {
                return Err(ControlError::InvalidInput);
            }
            quoted = !quoted;
            token_quoted = true;
            started = true;
        } else if character.is_whitespace() && !quoted {
            if started {
                words.push(Token {
                    value: core::mem::take(&mut word),
                    quoted: token_quoted,
                });
                started = false;
                token_quoted = false;
                token_unquoted = false;
            }
        } else {
            if !quoted && token_quoted {
                return Err(ControlError::InvalidInput);
            }
            word.push(character);
            if !quoted {
                token_unquoted = true;
            }
            started = true;
        }
    }
    if quoted || escaped {
        return Err(ControlError::InvalidInput);
    }
    if started {
        words.push(Token {
            value: word,
            quoted: token_quoted,
        });
    }
    Ok(words)
}

fn normalize_command(words: &[String]) -> String {
    words
        .iter()
        .enumerate()
        .map(|(index, word)| {
            if index % 2 == 0 || index + 1 == words.len() {
                return word.clone();
            }
            let mut quoted = String::from("\"");
            for character in word.chars() {
                match character {
                    '"' => quoted.push_str("\\\""),
                    '\\' => quoted.push_str("\\\\"),
                    '\n' => quoted.push_str("\\n"),
                    '\r' => quoted.push_str("\\r"),
                    '\t' => quoted.push_str("\\t"),
                    _ => quoted.push(character),
                }
            }
            quoted.push('"');
            quoted
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn split_commands(input: &str) -> Result<Vec<&str>, ControlError> {
    let mut commands = Vec::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut start = 0;
    for (index, character) in input.char_indices() {
        if escaped {
            escaped = false;
        } else if quoted && character == '\\' {
            escaped = true;
        } else if character == '"' {
            quoted = !quoted;
        } else if !quoted && matches!(character, '\n' | ';') {
            commands.push(input[start..index].trim());
            start = index + character.len_utf8();
        }
    }
    if quoted || escaped {
        return Err(ControlError::InvalidInput);
    }
    commands.push(input[start..].trim());
    Ok(commands)
}

fn effective(rules: &[Rule], site: &Descriptor, level: LevelFilter) -> bool {
    rules
        .iter()
        .rev()
        .find(|rule| rule.selector.matches(site))
        .map_or_else(|| level.is_enabled(Level::Debug), |rule| rule.enabled)
}

fn apply_rules(rules: &[Rule], level: LevelFilter) -> Result<(), UpdateError> {
    let updates: Vec<_> = catalog()
        .sites
        .iter()
        .filter_map(|site| {
            let enabled = effective(rules, site, level);
            (enabled != site.enabled()).then(|| Update::new(site, enabled))
        })
        .collect();
    dynamic_debug::apply(&updates)
}

/// Executes newline- or semicolon-separated commands in one transaction.
///
/// Selectors are combined with AND. Wildcards `*` and `?` match the full Rust
/// path. Later matching rules override earlier rules. Bare `+p`/`-p` match all.
/// Quote values containing whitespace or command separators. A line requires a file.
/// Quotes preserve whitespace and command separators inside a value.
/// Within quotes, `\"`, `\\`, `\n`, `\r` and `\t` are unescaped.
pub fn write_control(input: &str) -> Result<(), ControlError> {
    dynamic_debug::check_update_context()?;
    if input.len() > MAX_COMMAND_BYTES {
        return Err(ControlError::LimitExceeded);
    }
    if input.contains('\0') {
        return Err(ControlError::InvalidInput);
    }
    let commands: Vec<_> = split_commands(input)?
        .into_iter()
        .filter(|line| !line.is_empty())
        .map(parse)
        .collect::<Result<_, _>>()?;
    if commands.is_empty() {
        return Err(ControlError::InvalidInput);
    }
    if !dynamic_debug::is_ready() {
        return Err(ControlError::Update(UpdateError::Unavailable));
    }
    let catalog = catalog();
    let mut state = STATE.lock();
    if let [Command::Add(selector, enabled, text)] = commands.as_slice() {
        if state.rules.len() == MAX_RULES {
            return Err(ControlError::LimitExceeded);
        }
        let next_id = state
            .next_id
            .checked_add(1)
            .ok_or(ControlError::LimitExceeded)?;
        let rule = Rule {
            id: state.next_id,
            selector: selector.clone(),
            enabled: *enabled,
            command: text.clone(),
        };
        let updates: Vec<_> = catalog
            .matching(selector)
            .into_iter()
            .filter_map(|index| {
                let site = catalog.sites[index.0];
                (site.enabled() != *enabled).then(|| Update::new(site, *enabled))
            })
            .collect();
        // Allocate before changing code. Publication below cannot allocate or
        // fail after the backend has committed the requested effective states.
        state.rules.reserve(1);
        dynamic_debug::apply(&updates)?;
        state.rules.push(rule);
        state.next_id = next_id;
        return Ok(());
    }
    let mut candidate = state.rules.clone();
    let mut pending = BTreeMap::new();
    let level = ostd::log::max_level();
    let mut next_id = state.next_id;
    for command in commands {
        match command {
            Command::Clear => {
                candidate.clear();
                pending.extend(
                    (0..catalog.sites.len())
                        .map(|index| (SiteId(index), level.is_enabled(Level::Debug))),
                );
            }
            Command::Delete(id) => {
                let index = candidate
                    .iter()
                    .position(|rule| rule.id == id)
                    .ok_or(ControlError::RuleNotFound)?;
                let removed = candidate.remove(index);
                for site in catalog.matching(&removed.selector) {
                    pending.insert(site, effective(&candidate, catalog.sites[site.0], level));
                }
            }
            Command::Add(selector, enabled, text) => {
                if candidate.len() == MAX_RULES {
                    return Err(ControlError::LimitExceeded);
                }
                // The appended rule wins for its entire match set. Stage only
                // those sites, without replaying any earlier rules.
                for site in catalog.matching(&selector) {
                    pending.insert(site, enabled);
                }
                candidate.push(Rule {
                    id: next_id,
                    selector,
                    enabled,
                    command: text,
                });
                next_id = next_id.checked_add(1).ok_or(ControlError::LimitExceeded)?;
            }
        }
    }
    let updates: Vec<_> = pending
        .into_iter()
        .filter_map(|(index, enabled)| {
            let site = catalog.sites[index.0];
            (site.enabled() != enabled).then(|| Update::new(site, enabled))
        })
        .collect();
    dynamic_debug::apply(&updates)?;
    state.rules = candidate;
    state.next_id = next_id;
    Ok(())
}

/// Returns one consistent committed snapshot, independent of future writes.
pub fn snapshot() -> Snapshot {
    let state = STATE.lock();
    let mut sites: Vec<_> = dynamic_debug::descriptors()
        .map(|site| SiteState {
            descriptor: site,
            enabled: site.enabled(),
        })
        .collect();
    sites.sort_by_key(|site| {
        (
            site.descriptor.file(),
            site.descriptor.line(),
            site.descriptor.module(),
            site.descriptor.func(),
        )
    });
    Snapshot {
        rules: state.rules.clone(),
        sites,
    }
}

fn set_level(level: LevelFilter) -> Result<(), UpdateError> {
    dynamic_debug::check_update_context()?;
    let state = STATE.lock();
    apply_rules(&state.rules, level)?;
    ostd::log::commit_max_level(level);
    Ok(())
}

pub(super) fn init() {
    dynamic_debug::register_level_updater(set_level);
}

fn glob(pattern: &str, value: &str) -> bool {
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();
    let (mut p, mut v) = (0, 0);
    let mut star = None;
    let mut retry = 0;
    while v < value.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            retry = v;
        } else if let Some(position) = star {
            retry += 1;
            v = retry;
            p = position + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(ktest)]
mod test;
