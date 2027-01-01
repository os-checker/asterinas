// SPDX-License-Identifier: MPL-2.0

//! Dynamic-debug selection and transactional rule management.

use alloc::{boxed::Box, collections::BTreeMap, string::String, vec::Vec};

use ostd::{
    log::{
        Level, LevelFilter,
        dynamic_debug::{self, Descriptor, PolicyHandle, Update, UpdateError},
    },
    sync::Mutex,
};

/// Maximum size of a single control request in bytes.
pub const MAX_COMMAND_BYTES: usize = 4096;
const MAX_RULES: usize = 1024;

/// Errors reported by the dynamic-debug control interface.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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
    id: u64,
    command: String,
    selector: Selector,
    enabled: bool,
}

impl Rule {
    /// Returns the ID accepted by the delete command.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Returns the normalized command that can be replayed.
    pub fn command(&self) -> &str {
        &self.command
    }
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
struct SiteCatalog {
    sites: Box<[&'static Descriptor]>,
    files: SiteIndex,
    modules: SiteIndex,
    functions: SiteIndex,
}

type SiteIndex = BTreeMap<&'static str, Vec<SiteId>>;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct SiteId(usize);

impl SiteCatalog {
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
                .filter(|&SiteId(index)| selector.matches(self.sites[index]))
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
                .filter(|&SiteId(id)| selector.matches(self.sites[id]))
                .collect();
        }
        (0..self.sites.len()).map(SiteId).collect()
    }
}

static CATALOG: spin::Once<SiteCatalog> = spin::Once::new();

fn catalog() -> &'static SiteCatalog {
    CATALOG.call_once(SiteCatalog::new)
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
        let id = tokens[1]
            .value
            .parse()
            .map_err(|_| ControlError::InvalidInput)?;
        return Ok(Command::Delete(id));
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

    let selector = parse_selector(selectors)?;
    let normalized = format_rule(&selector, enabled);
    if normalized.len() > MAX_COMMAND_BYTES {
        return Err(ControlError::LimitExceeded);
    }
    Ok(Command::Add(selector, enabled, normalized))
}

fn parse_line_range(value: &str) -> Result<(u32, u32), ControlError> {
    let (start, end) = value.split_once('-').unwrap_or((value, value));
    let start: u32 = start.parse().map_err(|_| ControlError::InvalidInput)?;
    let end: u32 = end.parse().map_err(|_| ControlError::InvalidInput)?;
    if start == 0 || start > end {
        return Err(ControlError::InvalidInput);
    }
    Ok((start, end))
}

fn parse_selector(selectors: &[Token]) -> Result<Selector, ControlError> {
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
        let value = &pair[1].value;
        let field = match pair[0].value.as_str() {
            "file" => &mut file,
            "module" => &mut selector.module,
            "func" => &mut selector.function,
            "line" => {
                if lines.is_some() {
                    return Err(ControlError::InvalidInput);
                }
                lines = Some(parse_line_range(value)?);
                continue;
            }
            _ => return Err(ControlError::InvalidInput),
        };
        if field.is_some() {
            return Err(ControlError::InvalidInput);
        }
        *field = Some(value.clone());
    }

    if let Some(pattern) = file {
        selector.file = Some(FileSelector { pattern, lines });
    } else if lines.is_some() {
        return Err(ControlError::InvalidInput);
    }

    Ok(selector)
}

enum TokenState {
    Empty,
    Unquoted,
    Quoted,
    Escaped,
    ClosedQuote,
}

fn tokenize(command: &str) -> Result<Vec<Token>, ControlError> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut state = TokenState::Empty;

    for character in command.chars() {
        match state {
            TokenState::Escaped => {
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
                state = TokenState::Quoted;
            }
            TokenState::Quoted => match character {
                '\\' => state = TokenState::Escaped,
                '"' => state = TokenState::ClosedQuote,
                _ => word.push(character),
            },
            TokenState::Empty => {
                if character == '"' {
                    state = TokenState::Quoted;
                } else if !character.is_whitespace() {
                    word.push(character);
                    state = TokenState::Unquoted;
                }
            }
            TokenState::Unquoted => {
                if character == '"' {
                    return Err(ControlError::InvalidInput);
                } else if character.is_whitespace() {
                    words.push(Token {
                        value: core::mem::take(&mut word),
                        quoted: false,
                    });
                    state = TokenState::Empty;
                } else {
                    word.push(character);
                }
            }
            TokenState::ClosedQuote => {
                if character.is_whitespace() {
                    words.push(Token {
                        value: core::mem::take(&mut word),
                        quoted: true,
                    });
                    state = TokenState::Empty;
                } else {
                    return Err(ControlError::InvalidInput);
                }
            }
        }
    }

    match state {
        TokenState::Empty => {}
        TokenState::Unquoted => words.push(Token {
            value: word,
            quoted: false,
        }),
        TokenState::ClosedQuote => words.push(Token {
            value: word,
            quoted: true,
        }),
        TokenState::Quoted | TokenState::Escaped => return Err(ControlError::InvalidInput),
    }
    Ok(words)
}

fn push_quoted_value(out: &mut String, value: &str) {
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(character),
        }
    }
    out.push('"');
}

fn format_rule(selector: &Selector, enabled: bool) -> String {
    fn push_field(out: &mut String, key: &str, value: &str) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(key);
        out.push(' ');
        push_quoted_value(out, value);
    }

    let mut out = String::new();
    if let Some(file) = &selector.file {
        push_field(&mut out, "file", &file.pattern);
        if let Some((start, end)) = file.lines {
            use core::fmt::Write;
            if start == end {
                let _ = write!(out, " line \"{start}\"");
            } else {
                let _ = write!(out, " line \"{start}-{end}\"");
            }
        }
    }
    if let Some(module) = &selector.module {
        push_field(&mut out, "module", module);
    }
    if let Some(function) = &selector.function {
        push_field(&mut out, "func", function);
    }
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(if enabled { "+p" } else { "-p" });
    out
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
    policy()?.apply(&updates, Some(level))
}

fn stage_rule_addition(
    rule_count: usize,
    next_id: &mut u64,
    selector: Selector,
    enabled: bool,
    command: String,
) -> Result<Rule, ControlError> {
    if rule_count == MAX_RULES {
        return Err(ControlError::LimitExceeded);
    }
    let id = *next_id;
    *next_id = id.checked_add(1).ok_or(ControlError::LimitExceeded)?;
    Ok(Rule {
        id,
        selector,
        enabled,
        command,
    })
}

/// Executes newline- or semicolon-separated commands in one transaction.
///
/// Selectors are combined with AND.
/// Wildcards `*` and `?` match the full Rust path.
/// Later matching rules override earlier rules.
/// Bare `+p`/`-p` match all.
/// Quote values containing whitespace, command separators, or double quotes.
/// A line selector requires a file selector.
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
        let mut next_id = state.next_id;
        let rule = stage_rule_addition(
            state.rules.len(),
            &mut next_id,
            selector.clone(),
            *enabled,
            text.clone(),
        )?;
        let updates: Vec<_> = catalog
            .matching(selector)
            .into_iter()
            .filter_map(|SiteId(index)| {
                let site = catalog.sites[index];
                (site.enabled() != *enabled).then(|| Update::new(site, *enabled))
            })
            .collect();
        // Allocate before changing code. Publication below cannot allocate or
        // fail after the backend has committed the requested effective states.
        state.rules.reserve(1);
        policy()?.apply(&updates, None)?;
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
                for site_id in catalog.matching(&removed.selector) {
                    let SiteId(index) = site_id;
                    pending.insert(site_id, effective(&candidate, catalog.sites[index], level));
                }
            }
            Command::Add(selector, enabled, text) => {
                let rule =
                    stage_rule_addition(candidate.len(), &mut next_id, selector, enabled, text)?;
                // The appended rule wins for its entire match set. Stage only
                // those sites, without replaying any earlier rules.
                for site_id in catalog.matching(&rule.selector) {
                    pending.insert(site_id, enabled);
                }
                candidate.push(rule);
            }
        }
    }

    let updates: Vec<_> = pending
        .into_iter()
        .filter_map(|(SiteId(index), enabled)| {
            let site = catalog.sites[index];
            (site.enabled() != enabled).then(|| Update::new(site, enabled))
        })
        .collect();
    policy()?.apply(&updates, None)?;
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
    apply_rules(&state.rules, level)
}

static POLICY: spin::Once<PolicyHandle> = spin::Once::new();

fn policy() -> Result<&'static PolicyHandle, UpdateError> {
    POLICY.get().ok_or(UpdateError::Unavailable)
}

pub(super) fn init() {
    POLICY.call_once(|| {
        dynamic_debug::register_level_updater(set_level)
            .expect("a dynamic debug policy manager is already registered")
    });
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
