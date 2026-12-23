//! Small lexers that are good enough to color code.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Comment,
    String,
    Number,
    Keyword,
    Type,
    Function,
    Property,
    Constant,
    Heading,
    Strong,
}

/// What a line starts inside of.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Code,
    /// Block comment and how deep it is nested.
    Comment(u8),
    /// String of the language's rule with this index.
    String(u8),
    /// Rust's raw string that ends with so many `#`.
    Raw(u8),
    Tag,
    Fence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    Code,
    Markup,
    Markdown,
    /// Keys before `=` or `:`, comments with `#`.
    Keys,
}

/// Start, end, whether `\` escapes, whether it may span lines.
type Quote = (&'static str, &'static str, bool, bool);

#[derive(Debug)]
pub struct Lang {
    pub name: &'static str,
    files: &'static [&'static str],
    style: Style,
    line: &'static [&'static str],
    block: Option<(&'static str, &'static str)>,
    nested: bool,
    quotes: &'static [Quote],
    keywords: &'static str,
    /// Around a line that is commented out.
    pub comment: (&'static str, &'static str),
    pub indent: &'static str,
    /// A colon at the end of a line starts a block.
    pub colon: bool,
    pub prose: bool,
    /// `'` also has other meanings than quoting.
    pub apostrophes: bool,
}

const PLAIN: Lang = Lang {
    name: "Plain text",
    files: &[],
    style: Style::Code,
    line: &[],
    block: None,
    nested: false,
    quotes: &[],
    keywords: "",
    comment: ("", ""),
    indent: "    ",
    colon: false,
    prose: true,
    apostrophes: false,
};

const CODE: Lang = Lang {
    line: &["//"],
    block: Some(("/*", "*/")),
    quotes: &[("\"", "\"", true, false), ("'", "'", true, false)],
    comment: ("//", ""),
    prose: false,
    ..PLAIN
};

const HASH: Lang = Lang {
    line: &["#"],
    block: None,
    comment: ("#", ""),
    ..CODE
};

const JS: &str = "as async await break case catch class const continue debugger default delete do else export extends finally for from function get if import in instanceof let new of return set static super switch this throw try typeof var void while with yield true false null undefined ";
const C: &str = "auto break case const continue default do else enum extern for goto if inline register restrict return sizeof static struct switch typedef union volatile while NULL true false int char float double void long short signed unsigned bool size_t #include #define #if #ifdef #ifndef #else #elif #endif #pragma #undef ";

static LANGS: &[Lang] = &[
    PLAIN,
    Lang {
        name: "Rust",
        files: &["rs"],
        nested: true,
        quotes: &[("\"", "\"", true, true)],
        keywords: "as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while bool char str u8 u16 u32 u64 u128 usize i8 i16 i32 i64 i128 isize f32 f64",
        apostrophes: true,
        ..CODE
    },
    Lang {
        name: "Python",
        files: &["py", "pyi", "pyw"],
        quotes: &[
            ("\"\"\"", "\"\"\"", true, true),
            ("'''", "'''", true, true),
            ("\"", "\"", true, false),
            ("'", "'", true, false),
        ],
        keywords: "and as assert async await break case class continue def del elif else except False finally for from global if import in is lambda match None nonlocal not or pass raise return self True try while with yield",
        colon: true,
        ..HASH
    },
    Lang {
        name: "JavaScript",
        files: &["js", "jsx", "mjs", "cjs"],
        quotes: &[
            ("\"", "\"", true, false),
            ("'", "'", true, false),
            ("`", "`", true, true),
        ],
        keywords: JS,
        indent: "  ",
        ..CODE
    },
    Lang {
        name: "TypeScript",
        files: &["ts", "tsx", "mts", "cts"],
        quotes: &[
            ("\"", "\"", true, false),
            ("'", "'", true, false),
            ("`", "`", true, true),
        ],
        keywords: "abstract any as async await boolean break case catch class const continue debugger declare default delete do else enum export extends false finally for from function get if implements import in infer instanceof interface is keyof let namespace never new null number object of private protected public readonly return satisfies set static string super switch symbol this throw true try type typeof undefined unknown var void while with yield",
        indent: "  ",
        ..CODE
    },
    Lang {
        name: "JSON",
        files: &["json", "jsonc", "json5", "webmanifest", "*.lock.json"],
        style: Style::Keys,
        keywords: "true false null",
        indent: "  ",
        ..CODE
    },
    Lang {
        name: "TOML",
        files: &["toml", "Cargo.lock", "poetry.lock"],
        style: Style::Keys,
        quotes: &[
            ("\"\"\"", "\"\"\"", true, true),
            ("'''", "'''", false, true),
            ("\"", "\"", true, false),
            ("'", "'", false, false),
        ],
        keywords: "true false",
        ..HASH
    },
    Lang {
        name: "YAML",
        files: &["yml", "yaml", ".clang-format"],
        style: Style::Keys,
        keywords: "true false null yes no on off",
        indent: "  ",
        colon: true,
        ..HASH
    },
    Lang {
        name: "INI",
        files: &[
            "ini",
            "cfg",
            "conf",
            "env",
            "properties",
            "desktop",
            "service",
            ".env",
            ".env.*",
            ".gitconfig",
            ".editorconfig",
            ".npmrc",
        ],
        style: Style::Keys,
        line: &["#", ";"],
        keywords: "true false",
        ..HASH
    },
    Lang {
        name: "Markdown",
        files: &["md", "markdown", "mdx"],
        style: Style::Markdown,
        comment: ("<!--", "-->"),
        indent: "  ",
        ..PLAIN
    },
    Lang {
        name: "HTML",
        files: &["html", "htm", "xhtml", "vue", "svelte"],
        style: Style::Markup,
        line: &[],
        block: Some(("<!--", "-->")),
        comment: ("<!--", "-->"),
        indent: "  ",
        ..CODE
    },
    Lang {
        name: "XML",
        files: &[
            "xml", "svg", "xsd", "xsl", "qrc", "ui", "plist", "csproj", "launch", "urdf",
        ],
        style: Style::Markup,
        line: &[],
        block: Some(("<!--", "-->")),
        comment: ("<!--", "-->"),
        indent: "  ",
        ..CODE
    },
    Lang {
        name: "CSS",
        files: &["css", "scss", "less", "sass"],
        style: Style::Keys,
        keywords: "@media @import @keyframes @font-face @supports @layer @use @include @mixin important auto none inherit initial",
        comment: ("/*", "*/"),
        indent: "  ",
        ..CODE
    },
    Lang {
        name: "Shell",
        files: &[
            "sh",
            "bash",
            "zsh",
            "fish",
            "ksh",
            ".bashrc",
            ".zshrc",
            ".profile",
            ".bash_profile",
            ".bash_aliases",
            "PKGBUILD",
        ],
        quotes: &[("\"", "\"", true, true), ("'", "'", false, true)],
        keywords: "if then else elif fi for while until do done case esac in function return exit local export set unset source alias echo cd end begin and or not switch readonly declare shift trap eval exec test true false",
        ..HASH
    },
    Lang {
        name: "C",
        files: &["c", "h"],
        keywords: C,
        ..CODE
    },
    Lang {
        name: "C++",
        files: &["cpp", "cc", "cxx", "hpp", "hh", "hxx", "ino", "inl"],
        keywords: "alignas alignof and auto bool break case catch char class co_await co_return co_yield concept const consteval constexpr const_cast continue decltype default delete do double dynamic_cast else enum explicit export extern false final float for friend goto if inline int long mutable namespace new noexcept not nullptr operator or override private protected public register reinterpret_cast requires return short signed sizeof static static_assert static_cast struct switch template this throw true try typedef typeid typename union unsigned using virtual void volatile while size_t #include #define #if #ifdef #ifndef #else #elif #endif #pragma #undef",
        ..CODE
    },
    Lang {
        name: "QML",
        files: &["qml"],
        keywords: "alias as async await bool break case catch color component const continue default delete do double else enum false finally for function if import in instanceof int let new null of on pragma property readonly real required return signal string switch this throw true try typeof undefined url var void while with",
        ..CODE
    },
    Lang {
        name: "Go",
        files: &["go", "go.mod"],
        quotes: &[
            ("\"", "\"", true, false),
            ("'", "'", true, false),
            ("`", "`", false, true),
        ],
        keywords: "any bool break byte case chan const continue default defer else error fallthrough false float32 float64 for func go goto if import int int8 int16 int32 int64 interface iota map nil package range return rune select string struct switch true type uint uint8 uint16 uint32 uint64 var",
        indent: "\t",
        ..CODE
    },
    Lang {
        name: "Java",
        files: &["java"],
        keywords: "abstract assert boolean break byte case catch char class const continue default do double else enum extends false final finally float for if implements import instanceof int interface long native new null package permits private protected public record return sealed short static super switch synchronized this throw throws transient true try var void volatile while yield",
        ..CODE
    },
    Lang {
        name: "Kotlin",
        files: &["kt", "kts", "gradle"],
        quotes: &[
            ("\"\"\"", "\"\"\"", false, true),
            ("\"", "\"", true, false),
            ("'", "'", true, false),
        ],
        keywords: "abstract actual as break by catch class companion const constructor continue crossinline data do else enum expect external false final finally for fun get if import in infix init inline inner interface internal is lateinit noinline null object open operator out override package private protected public reified return sealed set super suspend tailrec this throw true try typealias val var vararg when where while",
        ..CODE
    },
    Lang {
        name: "Swift",
        files: &["swift"],
        quotes: &[("\"\"\"", "\"\"\"", true, true), ("\"", "\"", true, false)],
        keywords: "actor as associatedtype async await break case catch class continue default defer deinit do else enum extension fallthrough false fileprivate final for func get guard if import in init inout internal is lazy let mutating nil open operator override private protocol public repeat rethrows return self Self set some static struct subscript super switch throw throws true try typealias unowned var weak where while",
        ..CODE
    },
    Lang {
        name: "C#",
        files: &["cs"],
        keywords: "abstract as async await base bool break byte case catch char checked class const continue decimal default delegate do double else enum event explicit extern false finally fixed float for foreach get if implicit in init int interface internal is lock long namespace new null object operator out override params private protected public readonly record ref return sbyte sealed set short sizeof static string struct switch this throw true try typeof uint ulong unsafe ushort using var virtual void volatile when where while yield",
        ..CODE
    },
    Lang {
        name: "Ruby",
        files: &[
            "rb", "Gemfile", "Rakefile", "gemspec", "Podfile", "Fastfile",
        ],
        keywords: "alias and begin break case class def defined do else elsif end ensure false for if in module next nil not or raise redo require require_relative rescue retry return self super then true undef unless until when while yield attr_accessor attr_reader",
        indent: "  ",
        ..HASH
    },
    Lang {
        name: "PHP",
        files: &["php"],
        line: &["//", "#"],
        keywords: "abstract and array as break callable case catch class clone const continue declare default do echo else elseif empty enum extends false final finally fn for foreach function global goto if implements include include_once instanceof insteadof interface isset list match namespace new null or print private protected public readonly require require_once return static switch throw trait true try unset use var while yield",
        ..CODE
    },
    Lang {
        name: "Lua",
        files: &["lua"],
        line: &["--"],
        block: Some(("--[[", "]]")),
        keywords: "and break do else elseif end false for function goto if in local nil not or repeat return then true until while",
        comment: ("--", ""),
        ..CODE
    },
    Lang {
        name: "SQL",
        files: &["sql"],
        line: &["--"],
        keywords: "add all alter and as asc begin between by case commit constraint create default delete desc distinct drop else end exists foreign from full group having if in index inner insert into is join key left like limit not null offset on or order outer primary references right rollback select set table then union unique update values view when where with",
        comment: ("--", ""),
        ..CODE
    },
    Lang {
        name: "Dockerfile",
        files: &["Dockerfile", "Containerfile", "dockerfile", "Dockerfile.*"],
        keywords: "FROM RUN CMD LABEL EXPOSE ENV ADD COPY ENTRYPOINT VOLUME USER WORKDIR ARG ONBUILD STOPSIGNAL HEALTHCHECK SHELL AS",
        ..HASH
    },
    Lang {
        name: "Makefile",
        files: &["Makefile", "makefile", "GNUmakefile", "mk"],
        keywords: "ifeq ifneq ifdef ifndef else endif include define endef export override .PHONY",
        indent: "\t",
        ..HASH
    },
    Lang {
        name: "CMake",
        files: &["CMakeLists.txt", "cmake"],
        keywords: "if elseif else endif foreach endforeach while endwhile function endfunction macro endmacro return include project set unset option message add_executable add_library target_link_libraries target_include_directories target_compile_definitions find_package install ON OFF TRUE FALSE PRIVATE PUBLIC INTERFACE REQUIRED",
        ..HASH
    },
    Lang {
        name: "Ignore file",
        files: &[".gitignore", ".dockerignore", ".npmignore", ".ignore"],
        quotes: &[],
        ..HASH
    },
    Lang {
        name: "Robot Framework",
        files: &["robot", "resource"],
        quotes: &[],
        keywords: "IF ELSE END FOR IN WHILE TRY EXCEPT FINALLY RETURN BREAK CONTINUE",
        ..HASH
    },
];

/// Language by file name, else by the program named in the first line.
pub fn language(name: &str, first_line: &str) -> &'static Lang {
    let ext = name.rsplit_once('.').map(|(_, ext)| ext.to_lowercase());
    let fits = |pattern: &&str| match pattern.strip_suffix(".*") {
        Some(stem) => name.strip_prefix(stem).is_some_and(|r| r.starts_with('.')),
        None => *pattern == name || ext.as_deref() == Some(*pattern),
    };
    // Whole names are more exact than endings: CMakeLists.txt.
    if let Some(lang) = LANGS.iter().find(|l| l.files.contains(&name)) {
        return lang;
    }
    if let Some(lang) = LANGS.iter().find(|l| l.files.iter().any(fits)) {
        return lang;
    }
    let program = first_line.strip_prefix("#!").unwrap_or("");
    let program = program.rsplit(['/', ' ']).next().unwrap_or("");
    let wanted = match program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.') {
        "python" => "Python",
        "node" | "bun" | "deno" => "JavaScript",
        "ruby" => "Ruby",
        "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh" => "Shell",
        _ => "Plain text",
    };
    LANGS.iter().find(|l| l.name == wanted).unwrap_or(&LANGS[0])
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn word_len(text: &str) -> usize {
    text.find(|c| !is_word(c)).unwrap_or(text.len())
}

/// Color one line that starts in `state`: `out` gets the end and kind of each
/// part. Returns the state in which the next line starts.
pub(crate) fn scan(
    lang: &Lang,
    line: &str,
    state: State,
    mut out: impl FnMut(usize, Kind),
) -> State {
    match lang.style {
        Style::Markdown => return markdown(line, state, out),
        _ if lang.name == PLAIN.name => {
            if !line.is_empty() {
                out(line.len(), Kind::Text);
            }
            return State::Code;
        }
        _ => {}
    }
    let mut state = state;
    let mut at = 0;
    while at < line.len() {
        let rest = &line[at..];
        let (len, kind) = match state {
            State::Comment(depth) => {
                let (open, close) = lang.block.unwrap_or(("\0", "\0"));
                let end = rest.find(close);
                let start = rest.find(open).filter(|_| lang.nested);
                match (start, end) {
                    (Some(s), e) if e.is_none_or(|e| s < e) => {
                        state = State::Comment(depth.saturating_add(1));
                        (s + open.len(), Kind::Comment)
                    }
                    (_, Some(e)) => {
                        let up = State::Comment(depth.saturating_sub(1));
                        state = if depth <= 1 { State::Code } else { up };
                        (e + close.len(), Kind::Comment)
                    }
                    _ => (rest.len(), Kind::Comment),
                }
            }
            State::String(rule) => {
                let quote = lang.quotes[usize::from(rule)];
                let (len, closed) = string_end(rest, quote);
                if closed {
                    state = State::Code;
                }
                (len, Kind::String)
            }
            State::Raw(hashes) => {
                let close = format!("\"{}", "#".repeat(hashes.into()));
                match rest.find(&close) {
                    Some(i) => {
                        state = State::Code;
                        (i + close.len(), Kind::String)
                    }
                    None => (rest.len(), Kind::String),
                }
            }
            State::Tag => tag_part(rest, &mut state),
            State::Code | State::Fence if lang.style == Style::Markup => {
                markup_part(rest, lang, &mut state)
            }
            State::Code | State::Fence => code_part(line, at, lang, &mut state),
        };
        at += len.max(1);
        while !line.is_char_boundary(at) {
            at += 1;
        }
        out(at, kind);
    }
    match state {
        // Not closed at the end of the line, and not allowed to go on.
        State::String(rule) if !lang.quotes[usize::from(rule)].3 => State::Code,
        state => state,
    }
}

/// Bytes up to the end of a string, and whether it ends here.
fn string_end(text: &str, (_, close, escapes, _): Quote) -> (usize, bool) {
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        if rest.starts_with(close) {
            return (at + close.len(), true);
        }
        let skip = escapes && rest.starts_with('\\');
        let mut chars = rest.chars();
        at += chars.next().map_or(1, char::len_utf8);
        if skip {
            at += chars.next().map_or(0, char::len_utf8);
        }
    }
    (text.len(), false)
}

fn code_part(line: &str, at: usize, lang: &Lang, state: &mut State) -> (usize, Kind) {
    let rest = &line[at..];
    let before = line[..at].chars().next_back();
    // Lua's block comment starts like a line comment.
    if let Some((open, _)) = lang.block
        && rest.starts_with(open)
    {
        *state = State::Comment(1);
        return (open.len(), Kind::Comment);
    }
    let comment = lang.line.iter().any(|c| rest.starts_with(c));
    // `#` within words and `//` in addresses are no comments.
    let apart = before.is_none_or(|c| c.is_whitespace() || (c != ':' && lang.line[0] == "//"));
    if comment && (apart || lang.line[0] == "--") {
        return (rest.len(), Kind::Comment);
    }
    if lang.apostrophes {
        if let Some(raw) = rest
            .strip_prefix('r')
            .filter(|_| !before.is_some_and(is_word))
        {
            let hashes = raw.len() - raw.trim_start_matches('#').len();
            if raw[hashes..].starts_with('"') {
                *state = State::Raw(hashes.min(255) as u8);
                return (2 + hashes, Kind::String);
            }
        }
        if let Some(after) = rest.strip_prefix('\'') {
            let mut chars = after.chars();
            let first = chars.next();
            if first == Some('\\') {
                let end = after[1..].char_indices().skip(1).find(|(_, c)| *c == '\'');
                return (end.map_or(rest.len(), |(i, _)| i + 3), Kind::String);
            }
            if chars.next() == Some('\'') {
                return (2 + first.map_or(0, char::len_utf8), Kind::String);
            }
            return (1 + word_len(after), Kind::Type);
        }
    }
    let quote = lang.quotes.iter().position(|q| rest.starts_with(q.0));
    if let Some(i) = quote {
        let quote = lang.quotes[i];
        let (len, closed) = string_end(&rest[quote.0.len()..], quote);
        let len = quote.0.len() + len;
        if !closed {
            *state = State::String(i as u8);
        }
        let key = lang.style == Style::Keys && closed && is_key(&rest[len..]);
        return (len, if key { Kind::Property } else { Kind::String });
    }
    let first = rest.chars().next().unwrap_or(' ');
    if first.is_ascii_digit() {
        let more = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
        let len = rest.find(|c| !more(c)).unwrap_or(rest.len());
        // `0..10` is a range.
        let len = rest[..len].find("..").unwrap_or(len);
        return (len, Kind::Number);
    }
    if lang.style == Style::Keys
        && first == '['
        && line[..at].trim().is_empty()
        && lang.name != "JSON"
    {
        let section = rest.trim_end().ends_with(']') && lang.name != "YAML";
        if section {
            return (rest.len(), Kind::Heading);
        }
    }
    if !is_word(first) && !"#@$.".contains(first) {
        return (first.len_utf8(), Kind::Text);
    }
    let lead = usize::from(!is_word(first));
    let mut len = lead + word_len(&rest[lead..]);
    if lang.style == Style::Keys {
        // Keys such as `font-size` and `a.b`.
        let more = |c: char| is_word(c) || c == '-' || c == '.';
        let long = lead + rest[lead..].find(|c| !more(c)).unwrap_or(rest.len() - lead);
        let start = line[..at]
            .trim_start_matches([' ', '-', '{', ',', '\t'])
            .is_empty();
        if start && long > lead && is_key(&rest[long..]) {
            return (long, Kind::Property);
        }
        len = len.max(if first == '@' || first == '#' {
            long
        } else {
            0
        });
    }
    let word = &rest[..len];
    let has = |w: &str| lang.keywords.split(' ').any(|k| k == w);
    let sql = lang.name == "SQL" && has(&word.to_lowercase());
    if (len > lead && has(word)) || sql {
        let value = matches!(
            word,
            "true" | "false" | "null" | "nil" | "None" | "True" | "False"
        );
        return (len, if value { Kind::Constant } else { Kind::Keyword });
    }
    let after = &rest[len..];
    let kind = match first {
        '$' if len > lead => Kind::Property,
        '@' if len > lead => Kind::Type,
        '#' if lang.name == "CSS" => Kind::Number,
        _ if lead > 0 => return (lead, Kind::Text),
        _ if lang.style == Style::Keys => Kind::Text,
        _ if after.starts_with('(') || (after.starts_with("!(") && lang.name == "Rust") => {
            Kind::Function
        }
        c if c.is_uppercase() => {
            let shouted = word.len() > 1 && !word.chars().any(char::is_lowercase);
            if shouted { Kind::Constant } else { Kind::Type }
        }
        _ => Kind::Text,
    };
    (len, kind)
}

/// Whether what precedes `rest` is the key of a value.
fn is_key(rest: &str) -> bool {
    let rest = rest.trim_start();
    rest.starts_with(':') || (rest.starts_with('=') && !rest.starts_with("=="))
}

fn markup_part(rest: &str, lang: &Lang, state: &mut State) -> (usize, Kind) {
    if let Some((open, _)) = lang.block
        && rest.starts_with(open)
    {
        *state = State::Comment(1);
        return (open.len(), Kind::Comment);
    }
    if let Some(after) = rest.strip_prefix('<') {
        let name = after.trim_start_matches(['/', '!', '?']);
        let lead = rest.len() - name.len();
        let len = name.find(|c| !is_word(c) && !"-:.".contains(c));
        let len = len.unwrap_or(name.len());
        if len > 0 {
            *state = State::Tag;
            return (lead + len, Kind::Keyword);
        }
        return (1, Kind::Text);
    }
    if rest.starts_with('&')
        && let Some(end) = rest.find(';').filter(|e| *e < 12)
    {
        return (end + 1, Kind::Constant);
    }
    let len = rest[1..].find(['<', '&']).map_or(rest.len(), |i| i + 1);
    (if rest.is_char_boundary(len) { len } else { 1 }, Kind::Text)
}

fn tag_part(rest: &str, state: &mut State) -> (usize, Kind) {
    let first = rest.chars().next().unwrap_or(' ');
    match first {
        '>' => {
            *state = State::Code;
            (1, Kind::Keyword)
        }
        '/' | '?' => (1, Kind::Keyword),
        '"' | '\'' => {
            let end = rest[1..].find(first);
            (end.map_or(rest.len(), |i| i + 2), Kind::String)
        }
        c if is_word(c) || "@:#".contains(c) => {
            let len = rest.find(|c| !is_word(c) && !"-:.@#".contains(c));
            (len.unwrap_or(rest.len()), Kind::Property)
        }
        c => (c.len_utf8(), Kind::Text),
    }
}

fn markdown(line: &str, state: State, mut out: impl FnMut(usize, Kind)) -> State {
    let fence = line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~");
    let whole = |mut out: Box<dyn FnMut(usize, Kind) + '_>, kind| {
        if !line.is_empty() {
            out(line.len(), kind);
        }
    };
    if fence {
        whole(Box::new(out), Kind::Comment);
        return if state == State::Fence {
            State::Code
        } else {
            State::Fence
        };
    }
    if state == State::Fence {
        whole(Box::new(out), Kind::String);
        return State::Fence;
    }
    let text = line.trim_start();
    let hashes = text.len() - text.trim_start_matches('#').len();
    if (1..=6).contains(&hashes) && text[hashes..].starts_with([' ', '\t']) {
        whole(Box::new(out), Kind::Heading);
        return State::Code;
    }
    if text.starts_with('>') {
        whole(Box::new(out), Kind::Comment);
        return State::Code;
    }
    let mut at = line.len() - text.len();
    let digits = text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let marker = match text.as_bytes() {
        [b'-' | b'*' | b'+', b' ', ..] => 1,
        t if digits > 0 && t.get(digits) == Some(&b'.') => digits + 1,
        _ => 0,
    };
    if marker > 0 {
        at += marker;
        out(at, Kind::Keyword);
    }
    while at < line.len() {
        let rest = &line[at..];
        let pair = |mark: &str| {
            let inner = rest.strip_prefix(mark)?;
            let end = inner.find(mark).filter(|e| *e > 0)?;
            Some(end + 2 * mark.len())
        };
        let link = || {
            let middle = rest.starts_with('[').then(|| rest.find("](")).flatten()?;
            Some(middle + 2 + rest[middle + 2..].find(')')? + 1)
        };
        let (len, kind) = if let Some(len) = pair("`") {
            (len, Kind::String)
        } else if let Some(len) = pair("**").or_else(|| pair("__")) {
            (len, Kind::Strong)
        } else if let Some(len) = link() {
            (len, Kind::Function)
        } else {
            let first = rest.chars().next().map_or(1, char::len_utf8);
            let next = rest[first..].find(['`', '*', '_', '[']);
            (next.map_or(rest.len(), |i| first + i), Kind::Text)
        };
        at += len;
        out(at, kind);
    }
    State::Code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Document;

    /// Every colored part of `text` as "kind:part".
    fn parts(name: &str, text: &str) -> Vec<String> {
        let mut doc = Document::new(name, text);
        doc.prepare(usize::MAX);
        let mut out = Vec::new();
        for (i, line) in doc.lines().iter().enumerate() {
            let mut from = 0;
            for (to, kind) in doc.colors(i) {
                if kind != Kind::Text {
                    out.push(format!("{kind:?}:{}", &line[from..to]));
                }
                from = to;
            }
            assert_eq!(from, line.len(), "{line}");
        }
        out
    }

    #[test]
    fn code_is_colored() {
        assert_eq!(
            parts(
                "a.rs",
                "let s: &'a str = f('x', \"a\\\"b\"); // no\n/* a\n/* b */ c */ 0..10 r#\"x\"y\"# Vec MAX"
            ),
            [
                "Keyword:let",
                "Type:'a",
                "Keyword:str",
                "Function:f",
                "String:'x'",
                "String:\"a\\\"b\"",
                "Comment:// no",
                "Comment:/* a",
                "Comment:/* b */ c */",
                "Number:0",
                "Number:10",
                "String:r#\"x\"y\"#",
                "Type:Vec",
                "Constant:MAX",
            ]
        );
        assert_eq!(
            parts("a.py", "x = \"\"\"a\nb\"\"\" # c\ndef f(): return None"),
            [
                "String:\"\"\"a",
                "String:b\"\"\"",
                "Comment:# c",
                "Keyword:def",
                "Function:f",
                "Keyword:return",
                "Constant:None",
            ]
        );
        assert_eq!(
            parts("a.json", "{\"a\": \"b\", \"c\": [1, true]}"),
            [
                "Property:\"a\"",
                "String:\"b\"",
                "Property:\"c\"",
                "Number:1",
                "Constant:true"
            ]
        );
        assert_eq!(
            parts("a.toml", "[a.b]\nkey-x = 'v' # c"),
            [
                "Heading:[a.b]",
                "Property:key-x",
                "String:'v'",
                "Comment:# c"
            ]
        );
        assert_eq!(
            parts("a.yml", "- name: http://x # c\n  on: true"),
            [
                "Property:name",
                "Comment:# c",
                "Property:on",
                "Constant:true"
            ]
        );
        assert_eq!(
            parts("a.html", "<a href=\"x\">t &amp;</a>\n<!-- b\nc -->d"),
            [
                "Keyword:<a",
                "Property:href",
                "String:\"x\"",
                "Keyword:>",
                "Constant:&amp;",
                "Keyword:</a>",
                "Comment:<!-- b",
                "Comment:c -->",
            ]
        );
        assert_eq!(
            parts("README.md", "# T\n- a `b` **c** [d](e)\n```\nx\n```\nf"),
            [
                "Heading:# T",
                "Keyword:-",
                "String:`b`",
                "Strong:**c**",
                "Function:[d](e)",
                "Comment:```",
                "String:x",
                "Comment:```",
            ]
        );
    }

    #[test]
    fn languages_are_recognized() {
        for (name, first, want) in [
            ("CMakeLists.txt", "", "CMake"),
            ("notes.txt", "", "Plain text"),
            (".env.local", "", "INI"),
            ("run", "#!/usr/bin/env python3", "Python"),
            ("run", "#!/bin/bash", "Shell"),
            ("A.CPP", "", "C++"),
            ("Dockerfile.dev", "", "Dockerfile"),
        ] {
            assert_eq!(language(name, first).name, want, "{name}");
        }
    }
}
