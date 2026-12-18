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

/// Runs one investigation. Parses nothing and emits no code: the caller
/// owns the module, the analysis and the bytes, and one investigation
/// reuses all three for every anchor.
#[must_use]
pub fn investigate(
    module: &Module,
    analysis: &Analysis,
    bytes: &[u8],
    request: &Request,
) -> Report {
    let image = DataImage::of(module, &analysis.placements);
    let total = (module.func_imports.len() + module.funcs.len()) as u32;

    let mut limits = vec![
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

    let mut strings = Vec::with_capacity(request.strings.len());
    let mut resolved: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    for needle in &request.strings {
        let mut matches = find_string(module, &image, needle.as_bytes());
        matches.sort_by_key(|found| (found.segment, found.segment_offset));
        let addresses: std::collections::BTreeSet<i32> = matches
            .iter()
            .filter_map(|found| found.guest_address)
            .collect();
        let references = references_to(module, &addresses);
        for reference in &references {
            resolved.insert(reference.func);
        }
        strings.push(StringAnchor {
            value: needle.clone(),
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
        .map(|index| fact(module, analysis, &image, bytes, *index))
        .collect();

    Report {
        module: ModuleFact {
            sha256: sha256_hex(bytes),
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
            segment_offset: located.offset,
            file_offset: located.file_offset,
            active: located.active,
        });
    }
    let placed: std::collections::BTreeSet<u32> = image
        .placed_segments()
        .iter()
        .map(|placed| placed.segment)
        .collect();
    for (index, segment) in module.datas.iter().enumerate() {
        if placed.contains(&(index as u32)) || segment.bytes.len() < needle.len() {
            continue;
        }
        for (at, window) in segment.bytes.windows(needle.len()).enumerate() {
            if window == needle {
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

/// Every site that pushes one of `addresses` as an `i32.const`.
fn references_to(module: &Module, addresses: &std::collections::BTreeSet<i32>) -> Vec<RefSite> {
    let mut out = Vec::new();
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
                out.push(RefSite {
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
                "derived_message",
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
            let candidates: Vec<u32> = analysis
                .table
                .values()
                .filter(|func| crate::analysis::type_index_of(module, **func) == Some(*ty_index))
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
        && let Some(own_type) = type_index
    {
        for (caller, types) in &analysis.call_graph.calls_indirectly {
            if types.contains(&own_type) {
                indirect_candidates_from.push((*caller, own_type));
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
                covered.then(|| sha256_hex(&spans)),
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
                    "{{\"func\": {}, \"position\": {}, \"file_offset\": {}}}",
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
                        "{{\"segment\": {}, \"base\": {}, \"offset\": {}, \"length\": {}, \
                         \"active\": {}, \"file_offset\": {}}}",
                        located.segment,
                        located.base,
                        located.offset,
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

// SHA-256, written out because this crate holds to one dependency and a
// hash is not worth a second one. FIPS 180-4, no state beyond the round.

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// SHA-256 of `bytes` as lowercase hex.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_length = (bytes.len() as u64).wrapping_mul(8);
    let mut padded = bytes.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_length.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (at, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                chunk[4 * at],
                chunk[4 * at + 1],
                chunk[4 * at + 2],
                chunk[4 * at + 3],
            ]);
        }
        for at in 16..64 {
            let s0 = w[at - 15].rotate_right(7) ^ w[at - 15].rotate_right(18) ^ (w[at - 15] >> 3);
            let s1 = w[at - 2].rotate_right(17) ^ w[at - 2].rotate_right(19) ^ (w[at - 2] >> 10);
            w[at] = w[at - 16]
                .wrapping_add(s0)
                .wrapping_add(w[at - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7],
        );
        for at in 0..64 {
            let sum1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(sum1)
                .wrapping_add(choice)
                .wrapping_add(SHA256_K[at])
                .wrapping_add(w[at]);
            let sum0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = sum0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    let mut out = String::with_capacity(64);
    for value in state {
        out.push_str(&format!("{value:08x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::sha256_hex;

    #[test]
    fn sha256_matches_the_published_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Multi-block lengths, including the padding boundary at 56 mod 64.
        for (length, wanted) in [
            (
                55,
                "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318",
            ),
            (
                64,
                "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb",
            ),
            (
                192,
                "7cee24628d290c16183532716cc5a8a889bc951b4b0a1507c32b8e29cee01052",
            ),
            (
                1000,
                "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3",
            ),
        ] {
            assert_eq!(sha256_hex(&vec![b'a'; length]), wanted, "{length} bytes");
        }
    }
}
