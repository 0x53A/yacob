use crate::dsl::{
    AccessKind, CobIdSpec, EntryKind, MappingKind, OdDefinition, OdEntry, PdoDef, PdoDirection,
    PdoMappingDef, SubEntry, VarDef, DEFAULT_MUTABLE_PDO_MAPPINGS, PDO_MAX_MAPPINGS,
};
use proc_macro2::Span;
use syn::parse::{Parse, ParseStream};
use syn::{braced, bracketed, Ident, LitInt, LitStr, Result, Token, Visibility};

/// Parsed EDS macro declaration. The caller decides whether `source` is a
/// filesystem path or the EDS contents themselves.
pub struct EdsDefinition {
    pub vis: Visibility,
    pub name: Ident,
    pub source: String,
    /// Per-index capacity overrides for variable-length types.
    pub capacity_overrides: std::collections::HashMap<u16, usize>,
}

impl Parse for EdsDefinition {
    fn parse(input: ParseStream) -> Result<Self> {
        let vis: Visibility = input.parse()?;
        input.parse::<Token![struct]>()?;
        let name: Ident = input.parse()?;
        input.parse::<Token![=]>()?;
        let path_lit: LitStr = input.parse()?;

        // Optional: with { [0x1008] capacity = 32, ... }
        let mut capacity_overrides = std::collections::HashMap::new();
        if input.peek(Ident) {
            let kw: Ident = input.parse()?;
            if kw != "with" {
                return Err(syn::Error::new(kw.span(), "expected `with` or `;`"));
            }
            let content;
            braced!(content in input);
            while !content.is_empty() {
                let idx_content;
                bracketed!(idx_content in content);
                let idx_lit: LitInt = idx_content.parse()?;
                let index: u16 = idx_lit
                    .base10_parse()
                    .map_err(|_| syn::Error::new(idx_lit.span(), "expected u16 index"))?;
                let kw: Ident = content.parse()?;
                if kw != "capacity" {
                    return Err(syn::Error::new(kw.span(), "expected `capacity`"));
                }
                content.parse::<Token![=]>()?;
                let cap_lit: LitInt = content.parse()?;
                let cap: usize = cap_lit
                    .base10_parse()
                    .map_err(|_| syn::Error::new(cap_lit.span(), "expected usize capacity"))?;
                capacity_overrides.insert(index, cap);
                let _ = content.parse::<Token![,]>(); // optional trailing comma
            }
        }

        let _ = input.parse::<Token![;]>(); // optional trailing semicolon
        Ok(EdsDefinition {
            vis,
            name,
            source: path_lit.value(),
            capacity_overrides,
        })
    }
}

/// Absolute path of a file-based EDS declaration.
fn source_path(def: &EdsDefinition) -> Option<std::path::PathBuf> {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").ok()?;
    Some(std::path::Path::new(&manifest_dir).join(&def.source))
}

/// Tokens that make cargo rebuild the invoking crate when the EDS file
/// changes. A proc macro reading a file directly is otherwise invisible to
/// cargo's dependency tracking, and edits would leave stale generated code.
pub fn track_source(def: &EdsDefinition) -> proc_macro2::TokenStream {
    match source_path(def).filter(|path| path.is_file()) {
        Some(path) => {
            let path = path.to_string_lossy().into_owned();
            quote::quote! { const _: &[u8] = include_bytes!(#path); }
        }
        None => proc_macro2::TokenStream::new(),
    }
}

/// Parse an EDS file and convert it to an OdDefinition for codegen.
pub fn parse_eds_to_od(def: EdsDefinition) -> std::result::Result<OdDefinition, syn::Error> {
    let EdsDefinition {
        vis,
        name,
        source,
        capacity_overrides,
    } = def;

    // Resolve path relative to CARGO_MANIFEST_DIR
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR")
        .map_err(|_| syn::Error::new(Span::call_site(), "CARGO_MANIFEST_DIR not set"))?;
    let full_path = std::path::Path::new(&manifest_dir).join(&source);

    let content = std::fs::read_to_string(&full_path).map_err(|e| {
        syn::Error::new(
            Span::call_site(),
            format!("failed to read EDS file `{}`: {}", full_path.display(), e),
        )
    })?;

    parse_eds_source_to_od(vis, name, capacity_overrides, &content)
}

/// Parse EDS contents embedded in a macro invocation.
pub fn parse_eds_content_to_od(
    def: EdsDefinition,
) -> std::result::Result<OdDefinition, syn::Error> {
    let EdsDefinition {
        vis,
        name,
        source,
        capacity_overrides,
    } = def;
    parse_eds_source_to_od(vis, name, capacity_overrides, &source)
}

fn parse_eds_source_to_od(
    vis: Visibility,
    name: Ident,
    capacity_overrides: std::collections::HashMap<u16, usize>,
    content: &str,
) -> std::result::Result<OdDefinition, syn::Error> {
    let (entries, pdos) = parse_eds_content_with_overrides(content, &capacity_overrides)
        .map_err(|e| syn::Error::new(Span::call_site(), format!("EDS parse error: {e}")))?;

    Ok(OdDefinition {
        vis,
        name,
        entries,
        pdos,
        // EDS import of additional SDO servers (0x1201+) is not yet supported;
        // declare extra channels via the inline DSL. See
        // `_Tasks/additional-sdo-servers.md`.
        sdo_servers: Vec::new(),
        export_eds_path: None,
        use_alloc: false,
        validate_write_fn: None,
    })
}

/// Parse EDS file content into OD entries and PDO definitions.
#[allow(dead_code)]
fn parse_eds_content(content: &str) -> std::result::Result<(Vec<OdEntry>, Vec<PdoDef>), String> {
    parse_eds_content_with_overrides(content, &std::collections::HashMap::new())
}

fn parse_eds_content_with_overrides(
    content: &str,
    capacity_overrides: &std::collections::HashMap<u16, usize>,
) -> std::result::Result<(Vec<OdEntry>, Vec<PdoDef>), String> {
    let mut entries: Vec<OdEntry> = Vec::new();
    let mut current_section = String::new();
    let mut section_props: Vec<(String, String)> = Vec::new();

    // Collect all sections and their properties
    let mut sections: Vec<(String, Vec<(String, String)>)> = Vec::new();

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if !current_section.is_empty() {
                sections.push((current_section.clone(), section_props.clone()));
                section_props.clear();
            }
            current_section = line[1..line.len() - 1].to_string();
        } else if let Some((key, value)) = line.split_once('=') {
            section_props.push((key.trim().to_string(), value.trim().to_string()));
        }
    }
    if !current_section.is_empty() {
        sections.push((current_section, section_props));
    }

    validate_unique_object_sections(&sections)?;

    for (section, props) in &sections {
        if parse_section_index(section).is_some() {
            if let Some(raw) = get_prop(props, "DataType").filter(|v| !v.trim().is_empty()) {
                if parse_int(&raw)
                    .and_then(|value| u16::try_from(value).ok())
                    .is_none()
                {
                    return Err(format!(
                        "invalid UNSIGNED16 DataType `{raw}` in [{section}]"
                    ));
                }
            }
        }
    }

    // Parse object sections (hex indices like "1000", "1018sub1", etc.)
    // First pass: collect top-level objects and track their ObjectType
    let mut record_subs: std::collections::HashMap<u16, Vec<(u8, Vec<(String, String)>)>> =
        std::collections::HashMap::new();
    let mut obj_types: std::collections::HashMap<u16, u64> = std::collections::HashMap::new();

    for (section_name, props) in &sections {
        // Try to parse as a hex index
        if let Some((index, subindex)) = parse_section_index(section_name) {
            // Skip PDO comm/mapping indices — handled separately in extract_pdos
            // PDO records and 0x1021/0x1022 (Store EDS/Format) are generated.
            if is_pdo_index(index) || index == 0x1021 || index == 0x1022 {
                continue;
            }
            if let Some(sub) = subindex {
                record_subs
                    .entry(index)
                    .or_default()
                    .push((sub, props.clone()));
            } else {
                // Top-level object
                let obj_type = get_prop(props, "ObjectType")
                    .and_then(|v| parse_int(&v))
                    .unwrap_or(0x07); // default to VAR
                obj_types.insert(index, obj_type);

                if obj_type == 0x07 {
                    // VAR object
                    if let Some(entry) = parse_var_entry(index, 0, props, capacity_overrides)? {
                        entries.push(OdEntry {
                            index,
                            name: entry.name,
                            kind: EntryKind::Var(entry.var),
                        });
                    }
                }
                // Records/arrays will be assembled from sub-entries
            }
        }
    }

    // Mapped elements need individual field names in both OD and typed PDO
    // codegen. Keep those objects as records, even if their elements match.
    let mapped_indices: std::collections::HashSet<u16> = sections
        .iter()
        .filter_map(|(section, props)| {
            let (index, subindex) = parse_section_index(section)?;
            if subindex? == 0
                || (!(0x1600..=0x17FF).contains(&index) && !(0x1A00..=0x1BFF).contains(&index))
            {
                return None;
            }
            let descriptor = get_prop(props, "DefaultValue")?;
            let descriptor = u32::try_from(parse_int(&descriptor)?).ok()?;
            Some((descriptor >> 16) as u16)
        })
        .collect();

    // Second pass: assemble records/arrays from sub-entries
    for (index, subs) in &record_subs {
        let mut sub_entries = Vec::new();
        for (subindex, props) in subs {
            // Skip sub0 (number of entries) — codegen generates it automatically
            if *subindex == 0 {
                continue;
            }
            if let Some(entry) = parse_var_entry(*index, *subindex, props, capacity_overrides)? {
                sub_entries.push(entry);
            }
        }
        if !sub_entries.is_empty() {
            sub_entries.sort_by_key(|s| s.subindex);

            // Find name from the main section (needed for record name prefix)
            let main_name = sections
                .iter()
                .find(|(name, _)| {
                    parse_section_index(name)
                        .map(|(idx, sub)| idx == *index && sub.is_none())
                        .unwrap_or(false)
                })
                .and_then(|(_, props)| get_prop(props, "ParameterName"))
                .unwrap_or_else(|| format!("obj_{:04x}", index));

            // Prefix sub-entry names with record name to avoid field collisions
            let record_prefix = sanitize_name(&main_name);
            for sub in &mut sub_entries {
                let prefixed = format!("{}_{}", record_prefix, sub.name);
                sub.name = Ident::new(&prefixed, Span::call_site());
            }

            let obj_type = obj_types.get(index).copied().unwrap_or(0x09);

            if obj_type == 0x08 {
                // ARRAY: all non-sub0 entries share the same type.
                // Only use EntryKind::Array for larger homogeneous arrays (4+ elements)
                // where per-element defaults don't matter. Smaller arrays or arrays
                // with non-zero defaults are kept as records to preserve defaults.
                let all_zero_defaults = sub_entries.iter().all(|e| {
                    e.var
                        .default_value
                        .as_ref()
                        .map(|expr| {
                            let s = quote::ToTokens::to_token_stream(expr).to_string();
                            s == "0"
                                || s == "0x00"
                                || s == "0i32"
                                || s == "0u32"
                                || s == "0.0f32"
                                || s == "0.0f64"
                                || s == "false"
                        })
                        .unwrap_or(true) // None = no default = zero
                });
                let first = &sub_entries[0].var;
                let contiguous_and_uniform = sub_entries.iter().enumerate().all(|(i, element)| {
                    let var = &element.var;
                    usize::from(element.subindex) == i + 1
                        && var.type_name == first.type_name
                        && var.access == first.access
                        && var.pdo_mappable == first.pdo_mappable
                        && var.capacity == first.capacity
                });
                let use_array = (4..=254).contains(&sub_entries.len())
                    && !crate::dsl::is_variable_length_type(&first.type_name.to_string())
                    && all_zero_defaults
                    && contiguous_and_uniform
                    && !mapped_indices.contains(index);

                if use_array {
                    entries.push(OdEntry {
                        index: *index,
                        name: Ident::new(&sanitize_name(&main_name), Span::call_site()),
                        kind: EntryKind::Array(crate::dsl::ArrayDef {
                            element_type: first.type_name.clone(),
                            element_capacity: first.capacity,
                            count: sub_entries.len(),
                            access: first.access,
                            pdo_mappable: first.pdo_mappable,
                        }),
                    });
                } else {
                    // Keep as record to preserve per-element defaults
                    entries.push(OdEntry {
                        index: *index,
                        name: Ident::new(&sanitize_name(&main_name), Span::call_site()),
                        kind: EntryKind::Record(sub_entries),
                    });
                }
            } else {
                entries.push(OdEntry {
                    index: *index,
                    name: Ident::new(&sanitize_name(&main_name), Span::call_site()),
                    kind: EntryKind::Record(sub_entries),
                });
            }
        }
    }

    entries.sort_by_key(|e| e.index);

    // Third pass: extract PDO definitions from comm/mapping indices
    let pdos = extract_pdos(&sections, &mut entries)?;

    Ok((entries, pdos))
}

fn validate_unique_object_sections(
    sections: &[(String, Vec<(String, String)>)],
) -> std::result::Result<(), String> {
    let mut seen: std::collections::HashMap<(u16, Option<u8>), &str> =
        std::collections::HashMap::new();

    for (section_name, _) in sections {
        if let Some(address) = parse_section_index(section_name) {
            if let Some(previous) = seen.insert(address, section_name.as_str()) {
                let (index, subindex) = address;
                let address = match subindex {
                    Some(sub) => format!("0x{index:04X}:{sub:02X}"),
                    None => format!("0x{index:04X}"),
                };
                return Err(format!(
                    "duplicate EDS object section for OD address {address}: [{previous}] and [{section_name}]"
                ));
            }
        }
    }

    Ok(())
}

/// Check if an index is a PDO communication or mapping parameter.
fn is_pdo_index(index: u16) -> bool {
    matches!(index, 0x1400..=0x15FF | 0x1600..=0x17FF | 0x1800..=0x19FF | 0x1A00..=0x1BFF)
}

/// Extract PDO definitions from EDS PDO comm/mapping sections.
/// Also marks referenced OD entries as pdo_mappable if they aren't already.
fn extract_pdos(
    sections: &[(String, Vec<(String, String)>)],
    entries: &mut [OdEntry],
) -> std::result::Result<Vec<PdoDef>, String> {
    let mut pdos = Vec::new();

    // Helper: look up props for a given section like "1800sub2"
    let get_section_props = |section_key: &str| -> Option<&Vec<(String, String)>> {
        sections
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(section_key))
            .map(|(_, props)| props)
    };

    // (resolve_mapping is a free function below)

    // Parse TPDOs (comm: 0x1800+N, mapping: 0x1A00+N); CiA 301 allows up to 512
    for n in 0u16..512 {
        let comm_idx = 0x1800 + n;
        let map_idx = 0x1A00 + n;

        // Check if this TPDO exists (has a comm param section)
        let comm_key = format!("{:04X}", comm_idx);
        if get_section_props(&comm_key).is_none() {
            continue;
        }

        // Read COB-ID from sub1
        let cob_id = parse_pdo_cob_id_default(
            get_section_props(&format!("{:04X}sub1", comm_idx)),
            comm_idx,
        )?;

        // Read transmission type from sub2
        let transmission_type = parse_pdo_default(
            get_section_props(&format!("{:04X}sub2", comm_idx)),
            255u8,
            comm_idx,
            2,
            "transmission type",
        )?;
        validate_pdo_transmission_type(transmission_type, PdoDirection::Tpdo, comm_idx)?;

        // Read inhibit time from sub3
        let inhibit_time = parse_pdo_default(
            get_section_props(&format!("{:04X}sub3", comm_idx)),
            0u16,
            comm_idx,
            3,
            "inhibit time",
        )?;

        // Read event timer from sub5
        let event_timer = parse_pdo_default(
            get_section_props(&format!("{:04X}sub5", comm_idx)),
            0u16,
            comm_idx,
            5,
            "event timer",
        )?;

        // Read mapping count from mapping sub0
        let sub0_props = get_section_props(&format!("{:04X}sub0", map_idx));
        let map_count = parse_pdo_mapping_count(sub0_props, map_idx)?;
        let mapping = mapping_kind_from_eds(
            sub0_props,
            map_count,
            implemented_mapping_sub_count(sections, map_idx),
        );

        // Read mappings
        let mut mappings = Vec::new();
        for sub in 1..=map_count {
            let val = parse_pdo_default(
                get_section_props(&format!("{:04X}sub{:X}", map_idx, sub)),
                0u32,
                map_idx,
                sub,
                "PDO mapping descriptor",
            )?;
            mappings.push(resolve_mapping(val, entries).ok_or_else(|| {
                format!("0x{map_idx:04X} sub {sub}: unresolved active PDO mapping 0x{val:08X}")
            })?);
        }

        // Push even with no mappings: a comm-only PDO (disabled placeholder,
        // or intended for runtime remapping) must keep its comm params.
        pdos.push(PdoDef {
            direction: PdoDirection::Tpdo,
            number: n + 1,
            cob_id,
            transmission_type,
            inhibit_time,
            event_timer,
            mapping,
            mappings,
        });
    }

    // Parse RPDOs (comm: 0x1400+N, mapping: 0x1600+N); CiA 301 allows up to 512
    for n in 0u16..512 {
        let comm_idx = 0x1400 + n;
        let map_idx = 0x1600 + n;

        let comm_key = format!("{:04X}", comm_idx);
        if get_section_props(&comm_key).is_none() {
            continue;
        }

        let cob_id = parse_pdo_cob_id_default(
            get_section_props(&format!("{:04X}sub1", comm_idx)),
            comm_idx,
        )?;

        let transmission_type = parse_pdo_default(
            get_section_props(&format!("{:04X}sub2", comm_idx)),
            255u8,
            comm_idx,
            2,
            "transmission type",
        )?;
        validate_pdo_transmission_type(transmission_type, PdoDirection::Rpdo, comm_idx)?;

        // Sub 5 event timer = reception deadline monitoring for RPDOs
        let event_timer = parse_pdo_default(
            get_section_props(&format!("{:04X}sub5", comm_idx)),
            0u16,
            comm_idx,
            5,
            "event timer",
        )?;

        let sub0_props = get_section_props(&format!("{:04X}sub0", map_idx));
        let map_count = parse_pdo_mapping_count(sub0_props, map_idx)?;
        let mapping = mapping_kind_from_eds(
            sub0_props,
            map_count,
            implemented_mapping_sub_count(sections, map_idx),
        );

        let mut mappings = Vec::new();
        for sub in 1..=map_count {
            let val = parse_pdo_default(
                get_section_props(&format!("{:04X}sub{:X}", map_idx, sub)),
                0u32,
                map_idx,
                sub,
                "PDO mapping descriptor",
            )?;
            mappings.push(resolve_mapping(val, entries).ok_or_else(|| {
                format!("0x{map_idx:04X} sub {sub}: unresolved active PDO mapping 0x{val:08X}")
            })?);
        }

        pdos.push(PdoDef {
            direction: PdoDirection::Rpdo,
            number: n + 1,
            cob_id,
            transmission_type,
            inhibit_time: 0,
            event_timer,
            mapping,
            mappings,
        });
    }

    Ok(pdos)
}

/// Wire type of a PDO communication/mapping parameter, for error messages.
trait PdoWireType: TryFrom<u64> {
    const EDS_NAME: &'static str;
}

impl PdoWireType for u8 {
    const EDS_NAME: &'static str = "UNSIGNED8";
}

impl PdoWireType for u16 {
    const EDS_NAME: &'static str = "UNSIGNED16";
}

impl PdoWireType for u32 {
    const EDS_NAME: &'static str = "UNSIGNED32";
}

fn parse_pdo_cob_id_default(
    props: Option<&Vec<(String, String)>>,
    index: u16,
) -> std::result::Result<Option<CobIdSpec>, String> {
    let Some(raw) = props.and_then(|props| get_prop(props, "DefaultValue")) else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    parse_pdo_cob_id(&raw)
        .map(Some)
        .ok_or_else(|| format!("invalid PDO COB-ID `{raw}` at 0x{index:04X}:01"))
}

/// Read a PDO parameter's `DefaultValue` and narrow it to its wire type.
///
/// A missing key and an empty value both mean "not specified" and fall back to
/// the CiA 301 default. EDS files routinely write a bare `DefaultValue=` for a
/// parameter they leave at its default, so treating that as a parse failure
/// would reject ordinary vendor files. Anything non-empty must parse and fit:
/// a typo or an out-of-range value stays a hard error instead of silently
/// truncating into a different, valid mode.
fn parse_pdo_default<T: PdoWireType>(
    props: Option<&Vec<(String, String)>>,
    default: T,
    index: u16,
    subindex: u8,
    name: &str,
) -> std::result::Result<T, String> {
    let Some(raw) = props.and_then(|props| get_prop(props, "DefaultValue")) else {
        return Ok(default);
    };
    if raw.trim().is_empty() {
        return Ok(default);
    }
    let value = parse_int(&raw)
        .ok_or_else(|| format!("invalid {name} `{raw}` at 0x{index:04X}:{subindex:02X}"))?;
    T::try_from(value).map_err(|_| {
        format!(
            "{name} `{raw}` at 0x{index:04X}:{subindex:02X} does not fit {}",
            T::EDS_NAME
        )
    })
}

fn parse_pdo_mapping_count(
    props: Option<&Vec<(String, String)>>,
    index: u16,
) -> std::result::Result<u8, String> {
    let count = parse_pdo_default(props, 0u8, index, 0, "PDO mapping count")?;
    if count as usize > PDO_MAX_MAPPINGS {
        return Err(format!(
            "PDO mapping count `{count}` at 0x{index:04X}:00 exceeds this stack's limit of {PDO_MAX_MAPPINGS}"
        ));
    }
    Ok(count)
}

fn validate_pdo_transmission_type(
    value: u8,
    direction: PdoDirection,
    index: u16,
) -> std::result::Result<(), String> {
    if (241..=251).contains(&value) {
        return Err(format!(
            "reserved PDO transmission type `{value}` at 0x{index:04X}:02"
        ));
    }
    if direction == PdoDirection::Rpdo && matches!(value, 252 | 253) {
        return Err(format!(
            "RTR transmission type `{value}` at 0x{index:04X}:02 is TPDO-only"
        ));
    }
    Ok(())
}

/// Count how many mapping subindices (`1..=PDO_MAX_MAPPINGS`) are declared for `map_idx`.
fn implemented_mapping_sub_count(
    sections: &[(String, Vec<(String, String)>)],
    map_idx: u16,
) -> u8 {
    let mut highest = 0u8;
    for (section, _) in sections {
        if let Some((idx, Some(sub))) = parse_section_index(section) {
            if idx == map_idx && sub >= 1 && (sub as usize) <= PDO_MAX_MAPPINGS {
                highest = highest.max(sub);
            }
        }
    }
    highest
}

/// Map an EDS mapping-record AccessType + implemented capacity + `HighLimit` to
/// [`MappingKind`] (RFC §6.3).
fn mapping_kind_from_eds(
    sub0_props: Option<&Vec<(String, String)>>,
    active_count: u8,
    implemented_subs: u8,
) -> MappingKind {
    let access = sub0_props.and_then(|props| get_prop(props, "AccessType"));
    match access.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("ro") | Some("const") => MappingKind::Immutable,
        _ => {
            let high_limit = sub0_props
                .and_then(|props| get_prop(props, "HighLimit"))
                .and_then(|v| parse_int(&v))
                .and_then(|v| u8::try_from(v).ok())
                .map(|v| v.min(PDO_MAX_MAPPINGS as u8));
            let base_cap = if implemented_subs > 0 {
                match high_limit {
                    Some(hl) if hl < implemented_subs => hl,
                    _ => implemented_subs,
                }
            } else {
                high_limit.unwrap_or(DEFAULT_MUTABLE_PDO_MAPPINGS)
            };
            let max = base_cap
                .max(active_count)
                .max(1)
                .min(PDO_MAX_MAPPINGS as u8);
            MappingKind::Mutable { max }
        }
    }
}

/// Resolve a PDO mapping value (e.g. 0x60400010) to a field name in the OD,
/// and mark the referenced entry as pdo_mappable.
fn resolve_mapping(mapping_val: u32, entries: &mut [OdEntry]) -> Option<PdoMappingDef> {
    let mapped_index = (mapping_val >> 16) as u16;
    let mapped_sub = ((mapping_val >> 8) & 0xFF) as u8;
    let bit_length = mapping_val as u8;
    // CiA 301 dummy mapping (static data type index, padding — no OD entry).
    // Keep in sync with is_dummy_mapping_index in canopen-core/src/pdo/engine.rs.
    if (0x0001..=0x0007).contains(&mapped_index) {
        return Some(PdoMappingDef {
            field_name: Ident::new("__dummy_mapping", Span::call_site()),
            bit_length: Some(bit_length),
            raw_mapping: Some(mapping_val),
        });
    }
    for entry in entries.iter_mut() {
        match &mut entry.kind {
            EntryKind::Var(ref mut var) if entry.index == mapped_index && mapped_sub == 0 => {
                var.pdo_mappable = true;
                return Some(PdoMappingDef {
                    field_name: entry.name.clone(),
                    bit_length: Some(bit_length),
                    raw_mapping: None,
                });
            }
            EntryKind::Record(ref mut subs) if entry.index == mapped_index => {
                for sub in subs.iter_mut() {
                    if sub.subindex == mapped_sub {
                        sub.var.pdo_mappable = true;
                        return Some(PdoMappingDef {
                            field_name: sub.name.clone(),
                            bit_length: Some(bit_length),
                            raw_mapping: None,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Parse a PDO COB-ID value. `$NODEID+0xNNN` (either operand order) becomes
/// [`CobIdSpec::NodeRelative`] with the numeric base; plain hex/decimal values
/// become [`CobIdSpec::Absolute`]. Returns None if the value is unparseable.
fn parse_pdo_cob_id(value: &str) -> Option<CobIdSpec> {
    let v = value.trim();
    if v.eq_ignore_ascii_case("$NODEID") {
        Some(CobIdSpec::NodeRelative(0))
    } else if let Some((left, right)) = v.split_once('+') {
        let (left, right) = (left.trim(), right.trim());
        let base = if left.eq_ignore_ascii_case("$NODEID") {
            right
        } else if right.eq_ignore_ascii_case("$NODEID") {
            left
        } else {
            return None;
        };
        u32::try_from(parse_int(base)?)
            .ok()
            .map(CobIdSpec::NodeRelative)
    } else {
        u32::try_from(parse_int(v)?).ok().map(CobIdSpec::Absolute)
    }
}

fn parse_section_index(section: &str) -> Option<(u16, Option<u8>)> {
    let lower = section.to_lowercase();
    if let Some((idx_str, sub_str)) = lower.split_once("sub") {
        let index = u16::from_str_radix(idx_str, 16).ok()?;
        let subindex = u8::from_str_radix(sub_str, 16)
            .ok()
            .or_else(|| sub_str.parse().ok())?;
        Some((index, Some(subindex)))
    } else {
        let index = u16::from_str_radix(&lower, 16).ok()?;
        // Filter out non-object sections
        if index >= 0x1000 {
            Some((index, None))
        } else {
            None
        }
    }
}

fn parse_var_entry(
    _index: u16,
    subindex: u8,
    props: &[(String, String)],
    capacity_overrides: &std::collections::HashMap<u16, usize>,
) -> std::result::Result<Option<SubEntry>, String> {
    // Entries without a name or with a data type outside the supported set
    // are skipped (vendor EDS files commonly contain e.g. UNICODE_STRING or
    // TIME_OF_DAY objects that this stack cannot represent).
    let Some(name_str) = get_prop(props, "ParameterName") else {
        return Ok(None);
    };
    let Some(data_type_code) = get_prop(props, "DataType")
        .and_then(|v| parse_int(&v))
        .and_then(|v| u16::try_from(v).ok())
    else {
        return Ok(None);
    };
    let access_str = get_prop(props, "AccessType").unwrap_or_else(|| "ro".to_string());
    let default_str = get_prop(props, "DefaultValue").unwrap_or_default();
    let pdo_mapping = get_prop(props, "PDOMapping")
        .and_then(|v| parse_int(&v))
        .unwrap_or(0)
        != 0;

    let Some((rust_type, _size)) = datatype_to_rust(data_type_code) else {
        return Ok(None);
    };
    let is_varlen = crate::dsl::is_variable_length_type(rust_type);
    let access = match access_str.trim().to_lowercase().as_str() {
        "ro" => AccessKind::Ro,
        "const" => AccessKind::Const,
        // CiA 306: rwr/rww are read-write; the suffix only marks TPDO/RPDO mappability
        "rw" | "rwr" | "rww" => AccessKind::Rw,
        "wo" => AccessKind::Wo,
        other => {
            return Err(format!(
                "unknown AccessType `{other}` at 0x{_index:04X}:{subindex:02X} ({name_str})"
            ))
        }
    };

    let capacity = if is_varlen {
        let default_cap = match rust_type {
            "visible_string" => 64,
            "octet_string" => 256,
            "domain" => 512,
            _ => 256,
        };
        Some(
            capacity_overrides
                .get(&_index)
                .copied()
                .unwrap_or(default_cap),
        )
    } else {
        None
    };

    let default_value = if is_varlen {
        // Preserve string defaults for visible_string
        if rust_type == "visible_string" {
            let value = default_str.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(value);
            let literal = syn::LitStr::new(value, Span::call_site());
            Some(syn::parse_quote!(#literal))
        } else {
            None
        }
    } else if _index == 0x1014
        && subindex == 0
        && default_str.to_ascii_uppercase().contains("$NODEID")
    {
        let upper = default_str.trim().to_ascii_uppercase();
        let offset_str = upper
            .strip_prefix("$NODEID+")
            .or_else(|| upper.strip_suffix("+$NODEID"))
            .map(str::trim)
            .ok_or_else(|| {
                format!(
                    "unsupported $NODEID expression `{}` at 0x1014:00",
                    default_str.trim()
                )
            })?;
        let offset = parse_int(offset_str).and_then(|v| u32::try_from(v).ok()).ok_or_else(|| {
            format!(
                "invalid $NODEID offset `{}` at 0x1014:00",
                default_str.trim()
            )
        })?;
        Some(syn::parse_str::<syn::Expr>(&format!("node_id + 0x{offset:X}")).map_err(|e| e.to_string())?)
    } else {
        let normalized = normalize_default(&default_str, data_type_code).ok_or_else(|| {
            format!(
                "invalid DefaultValue `{}` for {rust_type} at 0x{_index:04X}:{subindex:02X} ({name_str})",
                default_str.trim()
            )
        })?;
        Some(syn::parse_str::<syn::Expr>(&normalized).map_err(|e| e.to_string())?)
    };

    Ok(Some(SubEntry {
        subindex,
        name: Ident::new(&sanitize_name(&name_str), Span::call_site()),
        var: VarDef {
            type_name: Ident::new(rust_type, Span::call_site()),
            capacity,
            default_value,
            access,
            pdo_mappable: pdo_mapping,
            external: false,
            upload_policy: crate::dsl::UploadPolicySpec::Default,
        },
    }))
}

fn get_prop(props: &[(String, String)], key: &str) -> Option<String> {
    props
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.clone())
}

fn parse_int(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse().ok()
    }
}

fn datatype_to_rust(code: u16) -> Option<(&'static str, usize)> {
    match code {
        0x0001 => Some(("bool", 1)),
        0x0002 => Some(("i8", 1)),
        0x0003 => Some(("i16", 2)),
        0x0004 => Some(("i32", 4)),
        0x0005 => Some(("u8", 1)),
        0x0006 => Some(("u16", 2)),
        0x0007 => Some(("u32", 4)),
        0x0008 => Some(("f32", 4)),
        0x0010 => Some(("i24", 3)),
        0x0016 => Some(("u24", 3)),
        0x0009 => Some(("visible_string", 0)),
        0x000A => Some(("octet_string", 0)),
        0x000F => Some(("domain", 0)),
        0x0011 => Some(("f64", 8)),
        0x0015 => Some(("i64", 8)),
        0x001B => Some(("u64", 8)),
        _ => None,
    }
}

fn sanitize_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    // Prefix keywords and identifiers that start with a digit.
    if s.chars().all(|c| c == '_') {
        "_unnamed".to_string()
    } else if syn::parse_str::<Ident>(&s).is_err() {
        format!("_{s}")
    } else {
        s
    }
}

/// Turn an EDS `DefaultValue` into a Rust literal for `data_type`, or `None`
/// if it is not a valid value of that type.
///
/// `$NODEID` expressions on non-PDO objects become 0: the generated OD has
/// no node-relative initializers outside the PDO COB-IDs.
fn normalize_default(value: &str, data_type: u16) -> Option<String> {
    let v = value.trim();
    let float_zero = || match data_type {
        0x0008 => Some("0.0f32".to_string()),
        0x0011 => Some("0.0f64".to_string()),
        0x0001 => Some("false".to_string()),
        _ => Some("0".to_string()),
    };
    if v.is_empty() || v.to_ascii_uppercase().contains("$NODEID") {
        return float_zero();
    }
    let hex = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X"));
    match data_type {
        // BOOLEAN
        0x0001 => match v.to_ascii_lowercase().as_str() {
            "0" | "false" => Some("false".into()),
            "1" | "true" => Some("true".into()),
            _ => None,
        },
        // REAL32 / REAL64: hex values are IEEE 754 bit patterns.
        0x0008 => match hex {
            Some(hex) => u32::from_str_radix(hex, 16)
                .ok()
                .map(|_| format!("f32::from_bits(0x{hex})")),
            None => v.parse::<f32>().ok().map(|value| {
                if value.is_finite() {
                    format!("{value:?}f32")
                } else {
                    format!("f32::from_bits({})", value.to_bits())
                }
            }),
        },
        0x0011 => match hex {
            Some(hex) => u64::from_str_radix(hex, 16)
                .ok()
                .map(|_| format!("f64::from_bits(0x{hex})")),
            None => v.parse::<f64>().ok().map(|value| {
                if value.is_finite() {
                    format!("{value:?}f64")
                } else {
                    format!("f64::from_bits({})", value.to_bits())
                }
            }),
        },
        _ => {
            let (bits, signed) = match data_type {
                0x0002 => (8, true),
                0x0003 => (16, true),
                0x0010 => (24, true),
                0x0004 => (32, true),
                0x0015 => (64, true),
                0x0005 => (8, false),
                0x0006 => (16, false),
                0x0016 => (24, false),
                0x0007 => (32, false),
                0x001B => (64, false),
                _ => return Some(v.to_string()),
            };
            let value: i128 = match hex {
                Some(hex) => {
                    // Hex is the raw bit pattern; reinterpret for signed types.
                    let raw = u64::from_str_radix(hex, 16).ok()?;
                    if bits < 64 && raw >> bits != 0 {
                        return None;
                    }
                    if signed && raw >> (bits - 1) & 1 == 1 {
                        raw as i128 - (1i128 << bits)
                    } else {
                        raw as i128
                    }
                }
                None => v.parse::<i128>().ok()?,
            };
            let (min, max) = if signed {
                (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
            } else {
                (0, (1i128 << bits) - 1)
            };
            (min..=max).contains(&value).then(|| value.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_vendor_string_arrays_and_identifiers() {
        let mut eds = "[2000]\nObjectType=8\nParameterName=Type\n".to_owned();
        for (sub, name) in ["In", "m/s²", "Match", "Ref"].into_iter().enumerate() {
            eds.push_str(&format!(
                "[2000sub{}]\nParameterName={name}\nDataType=9\n",
                sub + 1
            ));
        }
        eds.push_str("[2001]\nParameterName=Loop\nDataType=9\nDefaultValue=\"C:\\a \"quoted\"\"\n");
        let (entries, _) = parse_eds_content(&eds).unwrap();
        let EntryKind::Record(subs) = &entries[0].kind else {
            panic!("variable-length elements require individual storage");
        };
        assert_eq!(subs[1].name, "_type_m_s_");
        assert_eq!(entries[1].name, "_loop");
        let EntryKind::Var(var) = &entries[1].kind else {
            panic!("expected VAR")
        };
        let Some(syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(literal),
            ..
        })) = &var.default_value
        else {
            panic!("expected a string literal");
        };
        assert_eq!(literal.value(), "C:\\a \"quoted\"");
    }

    #[test]
    fn eds_array_keeps_sparse_and_pdo_mapped_elements_at_their_addresses() {
        let array = |subindices: &[u8]| {
            let mut eds = "[2000]\nObjectType=8\nParameterName=Channels\n".to_owned();
            for subindex in subindices {
                eds.push_str(&format!(
                    "[2000sub{subindex:X}]\nParameterName=Channel {subindex}\nDataType=5\nAccessType=rw\n"
                ));
            }
            eds
        };
        let (entries, _) = parse_eds_content(&array(&[1, 2, 3, 5])).unwrap();
        let EntryKind::Record(subs) = &entries[0].kind else {
            panic!("sparse addresses must be preserved");
        };
        assert_eq!(subs[3].subindex, 5);

        let mut eds = array(&[1, 2, 3, 4]);
        eds.push_str("[1800]\n[1A00sub0]\nDefaultValue=1\n[1A00sub1]\nDefaultValue=0x20000408\n");
        let (_, pdos) = parse_eds_content(&eds).unwrap();
        assert_eq!(pdos[0].mappings[0].field_name, "channels_channel_4");

        let unresolved = eds.replace("0x20000408", "0x20000508");
        let error = parse_eds_content(&unresolved).err().unwrap();
        assert!(error.contains("unresolved active PDO mapping 0x20000508"));
    }

    #[test]
    fn cob_id_defaults_do_not_truncate_or_ignore_expression_terms() {
        for value in [
            "0x100000181",
            "$NODEID+0x100000180",
            "$NODEID+0x180+1",
            "bad$NODEID+0x180",
            "oops",
        ] {
            let eds = format!("[1800]\nObjectType=9\n[1800sub1]\nDefaultValue={value}\n");
            assert!(parse_eds_content(&eds).is_err(), "accepted {value}");
        }
        for value in [
            "",
            "$NODEID",
            "$nodeid+0x180",
            "0x180+$NODEID",
            "0x80000181",
        ] {
            let eds = format!("[1800]\nObjectType=9\n[1800sub1]\nDefaultValue={value}\n");
            assert!(parse_eds_content(&eds).is_ok(), "rejected {value}");
        }
    }

    #[test]
    fn mapping_descriptor_overflow_is_rejected_in_both_directions() {
        for (comm, map) in [("1800", "1A00"), ("1400", "1600")] {
            for value in ["0x120000008", "18446744073709551616", "invalid"] {
                let eds = format!(
                    "[2000]\nParameterName=Value\nDataType=5\nAccessType=rw\n\
                    [{comm}]\nObjectType=9\n[{map}sub0]\nDefaultValue=1\n[{map}sub1]\nDefaultValue={value}\n"
                );
                assert!(parse_eds_content(&eds).is_err(), "accepted {value}");
            }
        }
    }

    #[test]
    fn datatype_code_does_not_wrap_into_a_supported_type() {
        let eds = "[2000]\nParameterName=Value\nDataType=0x10005\n";
        assert!(parse_eds_content(eds).is_err());
    }

    #[test]
    fn default_values_are_checked_against_their_type() {
        for (ty, value, expected) in [
            (0x0005, "255", Some("255")),
            (0x0005, "256", None),
            (0x0005, "-1", None),
            (0x0002, "-128", Some("-128")),
            (0x0002, "0xFF", Some("-1")),
            (0x0003, "0x8000", Some("-32768")),
            (0x0007, "0x1_0000_0000", None),
            (0x0007, "abc", None),
            (0x0001, "1", Some("true")),
            (0x0001, "0", Some("false")),
            (0x0001, "2", None),
            (0x0008, "1.5", Some("1.5f32")),
            (0x0008, "+1.5", Some("1.5f32")),
            (0x0008, "1.", Some("1.0f32")),
            (0x0011, ".5", Some("0.5f64")),
            (0x0008, "NaN", Some("f32::from_bits(2143289344)")),
            (0x0011, "inf", Some("f64::from_bits(9218868437227405312)")),
            (0x0008, "x", None),
            (0x0007, "$NODEID+0x80", Some("0")),
            (0x0007, "", Some("0")),
        ] {
            assert_eq!(
                normalize_default(value, ty).as_deref(),
                expected,
                "{value} as 0x{ty:04X}"
            );
        }
        let eds = "[2000]\nParameterName=Value\nDataType=0x0005\nDefaultValue=300\n";
        assert!(parse_eds_content(eds).unwrap_err().contains("invalid DefaultValue"));
    }

    #[test]
    fn access_type_is_checked_and_const_is_kept() {
        let eds = "[2000]\nParameterName=Value\nDataType=0x0005\nAccessType=xx\n";
        assert!(parse_eds_content(eds).unwrap_err().contains("unknown AccessType"));
        let eds = "[2000]\nParameterName=Value\nDataType=0x0005\nAccessType=const\n";
        let (entries, _) = parse_eds_content(eds).unwrap();
        match &entries[0].kind {
            EntryKind::Var(var) => assert_eq!(var.access, AccessKind::Const),
            _ => panic!("expected VAR"),
        }
    }

    #[test]
    fn duplicate_top_level_object_section_is_error() {
        let err = parse_eds_content(
            r#"
[1000]
ParameterName=Device Type
ObjectType=0x7
DataType=0x0007

[1000]
ParameterName=Different Name
ObjectType=0x7
DataType=0x0007
"#,
        )
        .unwrap_err();

        assert!(err.contains("duplicate EDS object section"));
        assert!(err.contains("0x1000"));
    }

    #[test]
    fn duplicate_subindex_section_is_error_even_with_different_spelling() {
        let err = parse_eds_content(
            r#"
[1018]
ParameterName=Identity
ObjectType=0x9

[1018sub1]
ParameterName=Vendor ID
ObjectType=0x7
DataType=0x0007

[1018sub01]
ParameterName=Different Name
ObjectType=0x7
DataType=0x0007
"#,
        )
        .unwrap_err();

        assert!(err.contains("duplicate EDS object section"));
        assert!(err.contains("0x1018:01"));
    }

    #[test]
    fn record_top_level_and_subzero_are_distinct_sections() {
        parse_eds_content(
            r#"
[1018]
ParameterName=Identity
ObjectType=0x9

[1018sub0]
ParameterName=Number of Entries
ObjectType=0x7
DataType=0x0005
DefaultValue=1

[1018sub1]
ParameterName=Vendor ID
ObjectType=0x7
DataType=0x0007
"#,
        )
        .unwrap();
    }

    #[test]
    fn pdo_parameters_reject_values_wider_than_their_wire_types() {
        for (section, value, expected) in [
            ("1800sub2", "256", "does not fit UNSIGNED8"),
            ("1800sub2", "not-a-number", "invalid transmission type"),
            ("1800sub3", "65536", "does not fit UNSIGNED16"),
            ("1800sub5", "0x10000", "does not fit UNSIGNED16"),
            ("1400sub5", "99999", "does not fit UNSIGNED16"),
            ("1A00sub0", "256", "does not fit UNSIGNED8"),
        ] {
            let comm_index = if section.starts_with("14") {
                "1400"
            } else {
                "1800"
            };
            let eds = format!(
                "[{comm_index}]\nParameterName=PDO communication\nObjectType=0x9\n\
                 [{section}]\nParameterName=Parameter\nObjectType=0x7\nDefaultValue={value}\n"
            );
            let err = parse_eds_content(&eds).unwrap_err();
            assert!(
                err.contains(expected),
                "{section}={value}: unexpected error: {err}"
            );
        }
    }

    #[test]
    fn pdo_parameters_treat_an_empty_default_value_as_unspecified() {
        // Vendor EDS files routinely write a bare `DefaultValue=` for a
        // parameter left at its CiA 301 default. That must import, not fail.
        let (_, pdos) = parse_eds_content(
            "[1800]\nParameterName=TPDO communication\nObjectType=0x9\n\
             [1800sub2]\nParameterName=Transmission type\nObjectType=0x7\nDefaultValue=\n\
             [1800sub3]\nParameterName=Inhibit time\nObjectType=0x7\nDefaultValue=   \n\
             [1800sub5]\nParameterName=Event timer\nObjectType=0x7\nDefaultValue=\n",
        )
        .expect("empty DefaultValue must fall back to the spec default");

        let tpdo = pdos
            .iter()
            .find(|p| p.direction == PdoDirection::Tpdo)
            .expect("TPDO1");
        assert_eq!(tpdo.transmission_type, 255);
        assert_eq!(tpdo.inhibit_time, 0);
        assert_eq!(tpdo.event_timer, 0);
    }

    #[test]
    fn pdo_mapping_count_rejects_values_above_stack_capacity() {
        let err = parse_eds_content(
            r#"
[1800]
ParameterName=TPDO communication
ObjectType=0x9

[1A00sub0]
ParameterName=Number of mapped objects
ObjectType=0x7
DefaultValue=65
"#,
        )
        .unwrap_err();

        assert!(err.contains("PDO mapping count `65`"));
        assert!(err.contains("limit of 64"));
    }

    #[test]
    fn pdo_transmission_type_rejects_reserved_and_wrong_direction_values() {
        for (comm_index, value, expected) in [
            ("1800", 245, "reserved PDO transmission type"),
            ("1400", 252, "is TPDO-only"),
            ("1400", 253, "is TPDO-only"),
        ] {
            let eds = format!(
                "[{comm_index}]\nParameterName=PDO communication\nObjectType=0x9\n\
                 [{comm_index}sub2]\nParameterName=Transmission type\nObjectType=0x7\nDefaultValue={value}\n"
            );
            let err = parse_eds_content(&eds).unwrap_err();
            assert!(
                err.contains(expected),
                "0x{comm_index}:02={value}: unexpected error: {err}"
            );
        }
    }
}
