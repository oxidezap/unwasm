//! Batch investigation of a module, for reading rather than translating.
//!
//! The question this answers is the one a probe used to answer by hand:
//! given a handful of strings, addresses and function indices in a module
//! with thousands of functions, which functions do they reach, what are
//! those functions called, what are their signatures and table slots, who
//! calls them, and which bytes in the file are their bodies. Answering it
//! took a throwaway program against the decoder, a rebuild of whatever
//! depended on the decoder, and one parse per question.
//!
//! Everything here is computed from one [`Module`], one [`Analysis`] and
//! the module bytes, in one pass each. No decompilation is emitted and
//! nothing is written to disk, so there is no full output to trim
//! afterwards. The JSON form is versioned, ordered, and carries no path,
//! so the same module and the same anchors produce the same bytes.
//!
//! Facts and hypotheses stay apart in the output. A direct caller, a
//! signature, a table slot and a body hash are read out of the bytes. A
//! name derived from a log message and a function an indirect call *could*
//! reach are labelled as such, with the reason attached, because the
//! module does not say either of them. [`Report::limits`] lists what was
//! not searched or not followed, so an empty answer can be told apart
//! from a search that never looked.

use crate::analysis::{Analysis, DataImage, Located};
use crate::module::{ExportKind, Module, Op};

/// The schema of the JSON this module writes. Bump on any shape change.
pub const SCHEMA: &str = "unwasm-investigation/1";

/// What to look for: strings, guest addresses and function indices.
#[derive(Debug, Clone, Default)]
pub struct Request {
    /// Text to find in the data segments and trace to the functions that
    /// push its address.
    pub strings: Vec<String>,
    /// Guest addresses to locate in the data image.
    pub addresses: Vec<i32>,
    /// Function indices to resolve directly.
    pub funcs: Vec<u32>,
}

/// The module as a whole, as the report states it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleFact {
    /// SHA-256 of the whole module file.
    pub sha256: String,
    /// Size of the module file in bytes.
    pub bytes: usize,
    /// Functions in total, imports included.
    pub functions: u32,
    /// Imported functions.
    pub imports: usize,
    /// Data segments in the module.
    pub data_segments: usize,
    /// Data segments the image could place at a guest address.
    pub placed_segments: usize,
}

/// One place a string anchor occurs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringMatch {
    /// Guest address, when the segment is placed. `None` for a segment
    /// whose placement was not recovered: the bytes are in the file, but
    /// no address names them.
    pub guest_address: Option<i32>,
    /// Which data segment holds it.
    pub segment: u32,
    /// Offset of the match inside that segment.
    pub segment_offset: u32,
    /// Byte offset into the wasm file.
    pub file_offset: u32,
    /// Whether the segment declares its own address.
    pub active: bool,
}

/// One instruction that pushes an investigated address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefSite {
    /// The guest address this site pushes.
    pub address: i32,
    /// The function containing it.
    pub func: u32,
    /// Which operator in that function, by index into its body.
    pub position: usize,
    /// Byte offset into the wasm file, when the decoder recorded one.
    pub file_offset: Option<u32>,
}

/// The answer for one string anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringAnchor {
    /// The string that was asked for.
    pub value: String,
    /// Every occurrence in the data segments, placed or not.
    pub matches: Vec<StringMatch>,
    /// Every site that pushes the guest address of a placed match.
    pub references: Vec<RefSite>,
}

/// The answer for one address anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressAnchor {
    /// The guest address that was asked for.
    pub value: i32,
    /// Where it sits, when a segment covers it.
    pub located: Option<Located>,
    /// The text there, when the bytes read as text.
    pub text: Option<String>,
}

/// The answer for one function anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuncAnchor {
    /// The index that was asked for.
    pub index: u32,
    /// Present when the module has that many functions.
    pub found: bool,
}

/// One function the investigation resolved, with what is fact and what is
/// not kept in separate fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionFact {
    /// Function index, imports included.
    pub index: u32,
    /// The name the investigation reports, when there is one.
    pub name: Option<String>,
    /// Where that name came from. `derived_message` is a hypothesis.
    pub name_source: &'static str,
    /// The message a derived name rests on, when it has one.
    pub name_evidence: Option<String>,
    /// Import `module::field`, when the function is imported.
    pub import: Option<String>,
    /// Signature type index.
    pub type_index: Option<u32>,
    /// Signature as the comments spell it, `(i32) -> (i32)`.
    pub signature: Option<String>,
    /// Parameter types, in order.
    pub params: Vec<&'static str>,
    /// Result types, in order.
    pub results: Vec<&'static str>,
    /// Exports naming this function.
    pub exports: Vec<String>,
    /// Table slots holding this function.
    pub table_slots: Vec<u32>,
    /// Functions that call this one directly. A fact.
    pub callers: Vec<u32>,
    /// Functions this one calls directly. A fact.
    pub callees: Vec<u32>,
    /// Direct call sites reaching this function.
    pub call_sites: usize,
    /// Indirect calls this function makes: `(type_index, signature,
    /// candidates)`. The candidates are functions in the table with that
    /// signature. They are what the call *could* reach, not what it does.
    pub indirect_calls: Vec<(u32, String, Vec<u32>)>,
    /// Functions whose indirect call could reach this one: `(caller,
    /// type_index)`. A candidate list, not a caller list.
    pub indirect_candidates_from: Vec<(u32, u32)>,
    /// File offset of the first operator, when a body was recorded.
    pub body_file_offset: Option<u32>,
    /// Bytes from the first operator to the end of the last.
    pub body_length: Option<u32>,
    /// SHA-256 over the bytes of every operator span, in order. The
    /// locals declaration and the trailing `End` are not included.
    pub body_sha256: Option<String>,
    /// Why there is no body hash, when there is none.
    pub body_absence: Option<&'static str>,
    /// Operators in the body.
    pub operators: usize,
    /// `block` operators in the body.
    pub blocks: usize,
    /// `loop` operators in the body.
    pub loops: usize,
    /// `if` operators in the body.
    pub ifs: usize,
    /// Deepest nesting of blocks, loops and conditionals.
    pub max_nesting: usize,
    /// String addresses this function pushes, with the text there.
    pub string_refs: Vec<(i32, String)>,
    /// Frame size in bytes when analysis found a frame.
    pub frame_size: Option<i32>,
    /// Whether the frame address escapes the function.
    pub frame_escapes: Option<bool>,
}

/// Everything one investigation found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// The module, identified by content.
    pub module: ModuleFact,
    /// One entry per requested string, in request order.
    pub strings: Vec<StringAnchor>,
    /// One entry per requested address, in request order.
    pub addresses: Vec<AddressAnchor>,
    /// One entry per requested function index, in request order.
    pub func_anchors: Vec<FuncAnchor>,
    /// Every function resolved, by index. The union of the requested
    /// indices and the functions that reference a matched string.
    pub functions: Vec<FunctionFact>,
    /// What was not searched or not followed, said rather than swallowed.
    pub limits: Vec<String>,
}

/// Computes a SHA-256 hex digest. Supplied by the caller on purpose:
/// this crate holds to its one dependency, so the maintained RustCrypto
/// implementation lives in the CLI (and in tests) rather than being
/// reimplemented here. A hand-written hash that is wrong by one constant
/// would invalidate every report it touched.
pub type HashFn<'a> = &'a dyn Fn(&[u8]) -> String;

/// Runs one investigation. Parses nothing and emits no code: the caller
/// owns the module, the analysis and the bytes, and one investigation
/// reuses all three for every anchor. `hash` digests the module bytes and
/// each resolved body.
#[must_use]
pub fn investigate(
    module: &Module,
    analysis: &Analysis,
    bytes: &[u8],
    request: &Request,
    hash: HashFn<'_>,
) -> Report {
    let image = DataImage::of(module, &analysis.placements);
    let total = (module.func_imports.len() + module.funcs.len()) as u32;

    let mut limits = vec![
        "function indices, guest addresses and file offsets are valid only for          the module sha256 at the top of this report; evidence from a module          with a different sha256 does not transfer"
            .to_string(),
        "string references are exact i32.const pushes of a guest address; \
         an address built by arithmetic is not followed"
            .to_string(),
        "indirect candidates are functions in the table with a matching \
         signature; the module does not say which slot a call_indirect \
         site reached at run time"
            .to_string(),
    ];
    let unplaced = unplaced_segments(module, analysis);
    if !unplaced.is_empty() {
        limits.push(format!(
            "{} data segment(s) have no recovered placement; their strings \
             are reported by file offset with no guest address: {}",
            unplaced.len(),
            unplaced
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    // One scan of the code for every string anchor together. Each anchor
    // used to rescan every operator in every function, so a batch of N
    // strings cost N full scans: the pass is the same either way, so it
    // is done once and indexed by the address each site pushes.
    let mut found_strings: Vec<(String, Vec<StringMatch>)> =
        Vec::with_capacity(request.strings.len());
    let mut wanted_addresses: std::collections::BTreeSet<i32> = Default::default();
    for needle in &request.strings {
        let mut matches = find_string(module, &image, needle.as_bytes());
        matches.sort_by_key(|found| (found.segment, found.segment_offset));
        wanted_addresses.extend(matches.iter().filter_map(|found| found.guest_address));
        found_strings.push((needle.clone(), matches));
    }
    let reference_index = references_to(module, &wanted_addresses);

    let mut strings = Vec::with_capacity(request.strings.len());
    let mut resolved: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    for (value, matches) in found_strings {
        // One entry per pushing site, however many segments put the
        // string at the same address: the sites are facts about the
        // code, and counting one twice would overstate them.
        let guests: std::collections::BTreeSet<i32> = matches
            .iter()
            .filter_map(|found| found.guest_address)
            .collect();
        let mut references: Vec<RefSite> = guests
            .into_iter()
            .flat_map(|guest| {
                reference_index
                    .get(&guest)
                    .into_iter()
                    .flat_map(|sites| sites.iter().cloned())
                    .collect::<Vec<_>>()
            })
            .collect();
        references.sort_by_key(|site| (site.func, site.position));
        for reference in &references {
            resolved.insert(reference.func);
        }
        strings.push(StringAnchor {
            value,
            matches,
            references,
        });
    }

    for index in &request.funcs {
        if *index < total {
            resolved.insert(*index);
        }
    }

    let functions = resolved
        .iter()
        .map(|index| fact(module, analysis, &image, bytes, *index, hash))
        .collect();

    Report {
        module: ModuleFact {
            sha256: hash(bytes),
            bytes: bytes.len(),
            functions: total,
            imports: module.func_imports.len(),
            data_segments: module.datas.len(),
            placed_segments: image.placed(),
        },
        strings,
        addresses: request
            .addresses
            .iter()
            .map(|address| AddressAnchor {
                value: *address,
                located: image.locate(*address),
                text: image.text(*address),
            })
            .collect(),
        func_anchors: request
            .funcs
            .iter()
            .map(|index| FuncAnchor {
                index: *index,
                found: *index < total,
            })
            .collect(),
        functions,
        limits,
    }
}

/// Segments the image could not place: passive with no recovered
/// placement, or an offset expression that is not a constant.
fn unplaced_segments(module: &Module, analysis: &Analysis) -> Vec<u32> {
    let mut out = Vec::new();
    for (index, segment) in module.datas.iter().enumerate() {
        let placed = matches!(segment.offset, Some(crate::module::ConstExpr::I32(_)))
            || analysis.placements.contains_key(&(index as u32));
        if !placed {
            out.push(index as u32);
        }
    }
    out
}

/// Every occurrence of `needle` in the data segments, placed ones by
/// guest address through the image and the rest by file offset.
fn find_string(module: &Module, image: &DataImage<'_>, needle: &[u8]) -> Vec<StringMatch> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    for located in image.find_bytes(needle) {
        out.push(StringMatch {
            guest_address: Some(located.address() as i32),
            segment: located.segment,
            segment_offset: located.source_offset + located.offset,
            file_offset: located.file_offset,
            active: located.active,
        });
    }
    // The rest of each original segment. A placed passive segment was
    // copied only in part, so matches outside the copied range are
    // still in the file and still reported, by file offset with no
    // guest address. Matches inside the copied range were reported
    // above with their address, and are not repeated here.
    let copied: std::collections::BTreeMap<u32, (u32, u32)> = image
        .placed_segments()
        .iter()
        .map(|placed| {
            (
                placed.segment,
                (placed.source_offset, placed.source_offset + placed.length),
            )
        })
        .collect();
    for (index, segment) in module.datas.iter().enumerate() {
        if segment.bytes.len() < needle.len() {
            continue;
        }
        let inside = |at: usize| {
            copied
                .get(&(index as u32))
                .is_some_and(|(lo, hi)| at as u32 >= *lo && at as u32 + needle.len() as u32 <= *hi)
        };
        for (at, window) in segment.bytes.windows(needle.len()).enumerate() {
            if window == needle && !inside(at) {
                out.push(StringMatch {
                    guest_address: None,
                    segment: index as u32,
                    segment_offset: at as u32,
                    file_offset: segment.file_offset + at as u32,
                    active: false,
                });
            }
        }
    }
    out
}

/// Every site that pushes one of `addresses` as an `i32.const`, grouped
/// by the address pushed, in function and operator order within a group.
fn references_to(
    module: &Module,
    addresses: &std::collections::BTreeSet<i32>,
) -> std::collections::BTreeMap<i32, Vec<RefSite>> {
    let mut out: std::collections::BTreeMap<i32, Vec<RefSite>> = Default::default();
    if addresses.is_empty() {
        return out;
    }
    let import_count = module.func_imports.len() as u32;
    for (at, func) in module.funcs.iter().enumerate() {
        let index = import_count + at as u32;
        for (position, op) in func.body.iter().enumerate() {
            let Op::I32Const(value) = op else {
                continue;
            };
            if addresses.contains(value) {
                out.entry(*value).or_default().push(RefSite {
                    address: *value,
                    func: index,
                    position,
                    file_offset: func.offsets.get(position).map(|(offset, _)| *offset),
                });
            }
        }
    }
    out
}

/// The facts and labelled hypotheses for one function.
fn fact(
    module: &Module,
    analysis: &Analysis,
    image: &DataImage<'_>,
    bytes: &[u8],
    index: u32,
    hash: HashFn<'_>,
) -> FunctionFact {
    let import_count = module.func_imports.len() as u32;
    let import = module.func_imports.get(index as usize).cloned();
    let defined = import
        .is_none()
        .then(|| module.funcs.get((index - import_count) as usize))
        .flatten()
        .cloned();

    let (name, name_source, name_evidence) = match module.func_name(index) {
        Some(named) => (Some(named.to_string()), "name_section", None),
        None => match analysis.derived_names.get(&index) {
            Some(derived) => (
                Some(derived.name.clone()),
                // The compiler's own `__func__` from an assert is not a
                // guess from a log line, and the report keeps the two
                // apart because their evidence differs.
                match derived.source {
                    crate::analysis::NameSource::Assert => "derived_assert",
                    crate::analysis::NameSource::Message { .. } => "derived_message",
                },
                Some(derived.evidence.clone()),
            ),
            None => (None, "none", None),
        },
    };

    let ty = module.func_type(index);
    let type_index = crate::analysis::type_index_of(module, index);

    let table_slots: Vec<u32> = analysis
        .table
        .iter()
        .filter(|(_, func)| **func == index)
        .map(|(slot, _)| *slot)
        .collect();

    // What an indirect call could reach, and who could reach this one.
    // Both are candidate lists: the table and the signature are facts,
    // the reach is not.
    let mut indirect_calls = Vec::new();
    if let Some(types) = analysis.call_graph.calls_indirectly.get(&index) {
        for ty_index in types {
            // By signature, not by type index: the type section can
            // declare the same signature at two indices, and a call
            // naming one reaches entries declared with the other.
            let wanted = module.types.get(*ty_index as usize);
            let candidates: Vec<u32> = analysis
                .table
                .values()
                .filter(|func| module.func_type(**func) == wanted)
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            indirect_calls.push((
                *ty_index,
                module.types.get(*ty_index as usize).map_or_else(
                    || format!("type {ty_index}"),
                    crate::codegen::signature_text,
                ),
                candidates,
            ));
        }
    }
    let mut indirect_candidates_from = Vec::new();
    if !table_slots.is_empty()
        && let Some(own) = module.func_type(index)
    {
        for (caller, types) in &analysis.call_graph.calls_indirectly {
            // Structural again, for the reason above: the caller's type
            // index need not be this function's type index.
            for ty in types
                .iter()
                .filter(|ty| module.types.get(**ty as usize) == Some(own))
            {
                indirect_candidates_from.push((*caller, *ty));
            }
        }
    }

    let (body_file_offset, body_length, body_sha256, body_absence) = match &defined {
        Some(func) if !func.offsets.is_empty() => {
            let start = func.offsets.first().map(|(offset, _)| *offset);
            let end = func.offsets.last().map(|(offset, length)| offset + length);
            let mut spans = Vec::with_capacity(func.offsets.len());
            let mut covered = true;
            for (offset, length) in &func.offsets {
                match bytes.get(*offset as usize..(*offset + *length) as usize) {
                    Some(span) => spans.extend_from_slice(span),
                    None => covered = false,
                }
            }
            (
                start,
                start.zip(end).map(|(first, last)| last - first),
                covered.then(|| hash(&spans)),
                (!covered).then_some("operator span past the end of the module bytes"),
            )
        }
        Some(_) => (
            None,
            None,
            None,
            Some("no operators recorded for this body"),
        ),
        None if import.is_some() => (
            None,
            None,
            None,
            Some("imported function: the module holds no body"),
        ),
        None => (None, None, None, Some("no such function")),
    };

    let (blocks, loops, ifs, max_nesting) = defined.as_ref().map_or((0, 0, 0, 0), |func| {
        let (mut blocks, mut loops, mut ifs, mut depth, mut most) = (0, 0, 0, 0usize, 0usize);
        for op in &func.body {
            match op {
                Op::Block(_) => {
                    blocks += 1;
                    depth += 1;
                }
                Op::Loop(_) => {
                    loops += 1;
                    depth += 1;
                }
                Op::If(_) => {
                    ifs += 1;
                    depth += 1;
                }
                Op::End => depth = depth.saturating_sub(1),
                _ => {}
            }
            most = most.max(depth);
        }
        (blocks, loops, ifs, most)
    });

    let mut string_refs: std::collections::BTreeMap<i32, String> = Default::default();
    if let Some(func) = &defined {
        for op in &func.body {
            if let Op::I32Const(value) = op
                && let Some(text) = image.text(*value)
            {
                string_refs.entry(*value).or_insert(text);
            }
        }
    }

    let frame = analysis.frames.get(&index);
    FunctionFact {
        index,
        name,
        name_source,
        name_evidence,
        import: import.map(|import| format!("{}::{}", import.module, import.field)),
        type_index,
        signature: ty.map(crate::codegen::signature_text),
        params: ty
            .map(|ty| ty.params.iter().map(|param| param.rust_name()).collect())
            .unwrap_or_default(),
        results: ty
            .map(|ty| ty.results.iter().map(|param| param.rust_name()).collect())
            .unwrap_or_default(),
        exports: module
            .exports
            .iter()
            .filter(|export| export.kind == ExportKind::Func && export.index == index)
            .map(|export| export.name.clone())
            .collect(),
        table_slots,
        callers: analysis
            .call_graph
            .callers_of(index)
            .iter()
            .copied()
            .collect(),
        callees: analysis
            .call_graph
            .calls_from(index)
            .iter()
            .copied()
            .collect(),
        call_sites: analysis.call_graph.sites_reaching(index),
        indirect_calls,
        indirect_candidates_from,
        body_file_offset,
        body_length,
        body_sha256,
        body_absence,
        operators: defined.as_ref().map_or(0, |func| func.body.len()),
        blocks,
        loops,
        ifs,
        max_nesting,
        string_refs: string_refs.into_iter().collect(),
        frame_size: frame.map(|frame| frame.size),
        frame_escapes: frame.map(|frame| frame.escapes),
    }
}

impl Report {
    /// The report as versioned JSON, one object, keys in a fixed order.
    ///
    /// Hand-written like the `names.json` index: the order is the schema,
    /// so it is not left to a serializer's map ordering. Strings that
    /// travel as numbers in other tools (i64 values, float bits) do not
    /// occur here; every number is a count, an index or an offset.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push_str("{\n");
        out.push_str(&format!("  \"schema\": {},\n", quoted(SCHEMA)));
        out.push_str(&format!(
            "  \"module\": {{\"sha256\": {}, \"bytes\": {}, \"functions\": {}, \
             \"imports\": {}, \"data_segments\": {}, \"placed_segments\": {}}},\n",
            quoted(&self.module.sha256),
            self.module.bytes,
            self.module.functions,
            self.module.imports,
            self.module.data_segments,
            self.module.placed_segments,
        ));
        out.push_str("  \"strings\": [");
        for (at, anchor) in self.strings.iter().enumerate() {
            if at > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "\n    {{\"value\": {}, \"matches\": [",
                quoted(&anchor.value)
            ));
            for (n, found) in anchor.matches.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                out.push_str(&format!(
                    "{{\"guest_address\": {}, \"segment\": {}, \"segment_offset\": {}, \
                     \"file_offset\": {}, \"active\": {}}}",
                    number_or_null(found.guest_address.map(i64::from)),
                    found.segment,
                    found.segment_offset,
                    found.file_offset,
                    found.active,
                ));
            }
            out.push_str("], \"references\": [");
            for (n, reference) in anchor.references.iter().enumerate() {
                if n > 0 {
                    out.push(',');
                }
                out.push_str(&format!(
                    "{{\"address\": {}, \"func\": {}, \"position\": {}, \"file_offset\": {}}}",
                    reference.address,
                    reference.func,
                    reference.position,
                    number_or_null(reference.file_offset.map(i64::from)),
                ));
            }
            out.push_str("]}");
        }
        out.push_str(if self.strings.is_empty() {
            "],\n"
        } else {
            "\n  ],\n"
        });
        out.push_str("  \"addresses\": [");
        for (at, anchor) in self.addresses.iter().enumerate() {
            if at > 0 {
                out.push(',');
            }
            let located = anchor.located.map_or_else(
                || "null".to_string(),
                |located| {
                    format!(
                        "{{\"segment\": {}, \"base\": {}, \"offset\": {}, \"source_offset\": {}, \
                         \"length\": {}, \"active\": {}, \"file_offset\": {}}}",
                        located.segment,
                        located.base,
                        located.offset,
                        located.source_offset,
                        located.length,
                        located.active,
                        located.file_offset,
                    )
                },
            );
            out.push_str(&format!(
                "\n    {{\"value\": {}, \"located\": {}, \"text\": {}}}",
                anchor.value,
                located,
                anchor.text.as_deref().map_or("null".to_string(), quoted),
            ));
        }
        out.push_str(if self.addresses.is_empty() {
            "],\n"
        } else {
            "\n  ],\n"
        });
        out.push_str("  \"func_anchors\": [");
        for (at, anchor) in self.func_anchors.iter().enumerate() {
            if at > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "{{\"index\": {}, \"found\": {}}}",
                anchor.index, anchor.found
            ));
        }
        out.push_str("],\n");
        out.push_str("  \"functions\": [");
        for (at, function) in self.functions.iter().enumerate() {
            if at > 0 {
                out.push(',');
            }
            out.push_str(&format!("\n    {}", function_json(function)));
        }
        out.push_str(if self.functions.is_empty() {
            "],\n"
        } else {
            "\n  ],\n"
        });
        out.push_str("  \"limits\": [");
        for (at, limit) in self.limits.iter().enumerate() {
            if at > 0 {
                out.push(',');
            }
            out.push_str(&format!("\n    {}", quoted(limit)));
        }
        out.push_str(if self.limits.is_empty() {
            "]\n"
        } else {
            "\n  ]\n"
        });
        out.push_str("}\n");
        out
    }
}

fn function_json(function: &FunctionFact) -> String {
    let list = |values: &[u32]| {
        values
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let words = |values: &[&'static str]| {
        values
            .iter()
            .map(|word| quoted(word))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut indirect = String::new();
    for (at, (ty, signature, candidates)) in function.indirect_calls.iter().enumerate() {
        if at > 0 {
            indirect.push_str(", ");
        }
        indirect.push_str(&format!(
            "{{\"type_index\": {}, \"signature\": {}, \"certainty\": \"candidate\", \
             \"candidates\": [{}]}}",
            ty,
            quoted(signature),
            list(candidates),
        ));
    }
    let mut from = String::new();
    for (at, (caller, ty)) in function.indirect_candidates_from.iter().enumerate() {
        if at > 0 {
            from.push_str(", ");
        }
        from.push_str(&format!(
            "{{\"caller\": {}, \"type_index\": {}, \"certainty\": \"candidate\"}}",
            caller, ty
        ));
    }
    let mut refs = String::new();
    for (at, (address, text)) in function.string_refs.iter().enumerate() {
        if at > 0 {
            refs.push_str(", ");
        }
        refs.push_str(&format!(
            "{{\"address\": {}, \"text\": {}}}",
            address,
            quoted(text)
        ));
    }
    format!(
        "{{\"index\": {}, \"name\": {}, \"name_source\": {}, \"name_evidence\": {}, \
         \"import\": {}, \"type_index\": {}, \"signature\": {}, \"params\": [{}], \
         \"results\": [{}], \"exports\": [{}], \"table_slots\": [{}], \
         \"callers\": [{}], \"callees\": [{}], \"call_sites\": {}, \
         \"indirect_calls\": [{}], \"indirect_candidates_from\": [{}], \
         \"body\": {{\"file_offset\": {}, \"length\": {}, \"sha256\": {}, \
         \"absence\": {}}}, \"structure\": {{\"operators\": {}, \"blocks\": {}, \
         \"loops\": {}, \"ifs\": {}, \"max_nesting\": {}}}, \
         \"string_refs\": [{}], \"frame\": {{\"size\": {}, \"escapes\": {}}}}}",
        function.index,
        function.name.as_deref().map_or("null".to_string(), quoted),
        quoted(function.name_source),
        function
            .name_evidence
            .as_deref()
            .map_or("null".to_string(), quoted),
        function
            .import
            .as_deref()
            .map_or("null".to_string(), quoted),
        number_or_null(function.type_index.map(i64::from)),
        function
            .signature
            .as_deref()
            .map_or("null".to_string(), quoted),
        words(&function.params),
        words(&function.results),
        function
            .exports
            .iter()
            .map(|name| quoted(name))
            .collect::<Vec<_>>()
            .join(", "),
        list(&function.table_slots),
        list(&function.callers),
        list(&function.callees),
        function.call_sites,
        indirect,
        from,
        number_or_null(function.body_file_offset.map(i64::from)),
        number_or_null(function.body_length.map(i64::from)),
        function
            .body_sha256
            .as_deref()
            .map_or("null".to_string(), quoted),
        function.body_absence.map_or("null".to_string(), quoted),
        function.operators,
        function.blocks,
        function.loops,
        function.ifs,
        function.max_nesting,
        refs,
        number_or_null(function.frame_size.map(i64::from)),
        function
            .frame_escapes
            .map_or("null".to_string(), |escapes| escapes.to_string()),
    )
}

fn number_or_null(value: Option<i64>) -> String {
    value.map_or_else(|| "null".to_string(), |value| value.to_string())
}

/// A JSON string literal, with the escapes JSON requires.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}
