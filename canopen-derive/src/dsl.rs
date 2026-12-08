use syn::parse::{Parse, ParseStream};
use syn::{braced, bracketed, parenthesized, Ident, LitInt, LitStr, Result, Token, Visibility};

/// Maximum PDO payload in bits (classic CANopen: 8 bytes). Mirrors
/// `canopen_core::pdo::PDO_MAX_PAYLOAD_BITS` — kept as a proc-macro-time copy so
/// the compile-time budget check runs during macro expansion.
pub const PDO_MAX_PAYLOAD_BITS: usize = 64;

/// Maximum mapping entries per PDO. Must equal
/// `canopen_core::pdo::PDO_MAX_MAPPINGS` (that constant sizes the generated
/// arrays); this copy drives the parse-time entry-count check.
pub const PDO_MAX_MAPPINGS: usize = 64;

/// Default mapping capacity for newly declared `mapping = mutable` PDOs (RFC §6.3).
pub const DEFAULT_MUTABLE_PDO_MAPPINGS: u8 = 8;

/// True if `index` is a stack-owned communication object (RFC §6.1).
pub const fn is_stack_index(index: u16) -> bool {
    matches!(
        index,
        0x1001
            | 0x1005..=0x1007
            | 0x1014..=0x1019
            | 0x1021..=0x1022
            | 0x1200..=0x127F
            | 0x1400..=0x1BFF
    )
}

/// Top-level OD definition parsed from the macro input.
#[derive(Debug)]
pub struct OdDefinition {
    pub vis: Visibility,
    pub name: Ident,
    pub entries: Vec<OdEntry>,
    pub pdos: Vec<PdoDef>,
    /// Additional SDO server declarations (`sdo_server[N](...)`). The default
    /// server (number 1, 0x1200) is always implicit and not listed here.
    pub sdo_servers: Vec<SdoServerDef>,
    /// If set, export the OD as an EDS file to this path (relative to CARGO_MANIFEST_DIR or absolute).
    pub export_eds_path: Option<String>,
    /// If true, use `alloc::string::String` / `alloc::vec::Vec<u8>` instead of heapless for
    /// variable-length types. Capacity parameters become optional.
    pub use_alloc: bool,
    /// If set, name of a user-defined function to call for `validate_write()`.
    /// The function must have signature: `fn(&Self, u16, u8, &[u8]) -> Result<(), canopen_core::od::OdError>`
    pub validate_write_fn: Option<Ident>,
}

/// A single OD entry (either a VAR or a RECORD/ARRAY with sub-entries).
#[derive(Debug, Clone)]
pub struct OdEntry {
    pub index: u16,
    pub name: Ident,
    pub kind: EntryKind,
}

#[derive(Debug, Clone)]
pub enum EntryKind {
    Var(VarDef),
    Record(Vec<SubEntry>),
    Array(ArrayDef),
}

#[derive(Debug, Clone)]
pub struct ArrayDef {
    pub element_type: Ident,
    /// Capacity for variable-length element types.
    pub element_capacity: Option<usize>,
    pub count: usize,
    pub access: AccessKind,
    pub pdo_mappable: bool,
}

#[derive(Debug, Clone)]
pub struct SubEntry {
    pub subindex: u8,
    pub name: Ident,
    pub var: VarDef,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadPolicySpec {
    Default,
    Const,
    Versioned,
    Snapshot,
}

#[derive(Debug, Clone)]
pub struct VarDef {
    pub type_name: Ident,
    /// Capacity for variable-length types (e.g. visible_string<32>).
    /// Required in no_alloc mode, optional with alloc or `external`.
    pub capacity: Option<usize>,
    pub default_value: Option<syn::Expr>,
    pub access: AccessKind,
    pub pdo_mappable: bool,
    /// External object (RFC §7.4): no OD storage, routed to `NodeHooks::external_*`.
    pub external: bool,
    /// Upload torn-read policy (RFC §7.3).
    pub upload_policy: UploadPolicySpec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum AccessKind {
    Ro,
    Rw,
    Wo,
    Const,
}

/// PDO definition parsed from `tpdo[N](...) { field, ... };` or `rpdo[N](...) { ... };`.
#[derive(Debug, Clone)]
pub struct PdoDef {
    pub direction: PdoDirection,
    /// 1-indexed PDO number (1..=512), matching CANopen naming (TPDO1, RPDO1, etc.).
    /// Numbers 1-4 have predefined COB-IDs (CiA 301 pre-defined connection set);
    /// numbers above 4 require an explicit `cob_id`.
    pub number: u16,
    /// COB-ID override. None = use predefined default (resolved at Node init with node_id).
    pub cob_id: Option<CobIdSpec>,
    pub transmission_type: u8,
    /// Inhibit time in 100μs units (TPDO only).
    pub inhibit_time: u16,
    /// CiA 301 event timer in ms (comm param sub 5). For TPDOs this is the
    /// transmission period (DSL: `event_timer = ...`); for RPDOs it is the
    /// reception deadline for deadline monitoring (DSL: `deadline = ...`).
    pub event_timer: u16,
    /// Whether the mapping record accepts SDO writes (CiA 301 "dynamic PDO
    /// mapping"). Default is immutable: the PDO's meaning is a device
    /// invariant.
    pub mapping: MappingKind,
    /// Field names referencing previously defined OD entries, with an optional
    /// bit length preserved from imported EDS mapping entries.
    pub mappings: Vec<PdoMappingDef>,
}

#[derive(Debug, Clone)]
pub struct PdoMappingDef {
    pub field_name: Ident,
    pub bit_length: Option<u8>,
    pub raw_mapping: Option<u32>,
}

/// Mutability of a PDO's mapping record (DSL: `mapping = mutable | mutable(max = N) | immutable`).
///
/// Immutable (the default) exposes the mapping entries as `const` in flash — SDO
/// writes are rejected, so what the PDO carries is a device invariant.
/// Mutable is CiA 301 dynamic PDO mapping with a per-PDO capacity `max` (default 8,
/// up to `PDO_MAX_MAPPINGS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingKind {
    Immutable,
    Mutable { max: u8 },
}

/// How a PDO's COB-ID is specified in the DSL (or an imported EDS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CobIdSpec {
    /// Fixed 11-bit COB-ID, used as-is on every node.
    /// DSL: `cob_id = 0x1B1`.
    Absolute(u32),
    /// Base + node ID, resolved when the node ID is known — lets multiple
    /// devices share one OD on the same network, like the predefined
    /// connection set does for PDOs 1-4.
    /// DSL: `cob_id = node_id + 0x1B0`. EDS: `$NODEID+0x1B0`.
    NodeRelative(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdoDirection {
    Tpdo,
    Rpdo,
}

/// An additional SDO server parameter record, parsed from
/// `sdo_server[N](cob_rx = ..., cob_tx = ...);`.
///
/// SDO server COB-IDs are a device design decision fixed at build time — the
/// generated OD records are `const` (read-only) and never remappable at runtime
/// (the CiA 302 SDO Manager is the only spec use for writable COB-IDs and is out
/// of scope). See `_Tasks/additional-sdo-servers.md`.
#[derive(Debug, Clone)]
pub struct SdoServerDef {
    /// 1-indexed server number. Number 1 is the implicit default (0x1200);
    /// declarations here are 2..=128, mapping to OD record `0x1200 + (N - 1)`.
    pub number: u16,
    /// COB-ID client→server (the request/rx COB-ID), OD sub 1.
    pub cob_rx: CobIdSpec,
    /// COB-ID server→client (the response/tx COB-ID), OD sub 2.
    pub cob_tx: CobIdSpec,
}

impl Parse for OdDefinition {
    fn parse(input: ParseStream) -> Result<Self> {
        // Parse optional attributes: #[export_eds(path = "...")], #[use_alloc]
        let mut export_eds_path = None;
        let mut use_alloc = false;
        let mut validate_write_fn = None;
        while input.peek(Token![#]) {
            input.parse::<Token![#]>()?;
            let attr_content;
            bracketed!(attr_content in input);
            let attr_name: Ident = attr_content.parse()?;
            if attr_name == "export_eds" {
                if !attr_content.peek(syn::token::Paren) {
                    return Err(syn::Error::new(
                        attr_name.span(),
                        "expected `export_eds(path = \"...\")`, e.g. #[export_eds(path = \"./my_device.eds\")]",
                    ));
                }
                let paren_content;
                parenthesized!(paren_content in attr_content);
                let key: Ident = paren_content.parse()?;
                if key != "path" {
                    return Err(syn::Error::new(
                        key.span(),
                        format!("unknown parameter `{key}`, expected `path`"),
                    ));
                }
                paren_content.parse::<Token![=]>()?;
                let path_lit: LitStr = paren_content.parse()?;
                export_eds_path = Some(path_lit.value());
            } else if attr_name == "use_alloc" {
                use_alloc = true;
            } else if attr_name == "validate_write" {
                // #[validate_write(my_function)]
                if !attr_content.peek(syn::token::Paren) {
                    return Err(syn::Error::new(
                        attr_name.span(),
                        "expected `validate_write(fn_name)`, e.g. #[validate_write(my_validate)]",
                    ));
                }
                let paren_content;
                parenthesized!(paren_content in attr_content);
                let fn_name: Ident = paren_content.parse()?;
                validate_write_fn = Some(fn_name);
            } else {
                return Err(syn::Error::new(
                    attr_name.span(),
                    format!(
                        "unknown attribute `{attr_name}`, expected `export_eds`, `use_alloc`, or `validate_write`"
                    ),
                ));
            }
        }

        let vis: Visibility = input.parse()?;
        input.parse::<Token![struct]>()?;
        let name: Ident = input.parse()?;

        let content;
        braced!(content in input);

        let mut entries = Vec::new();
        let mut pdos = Vec::new();
        let mut sdo_servers = Vec::new();
        while !content.is_empty() {
            // PDO / SDO-server definitions start with an ident (tpdo/rpdo/
            // sdo_server); regular OD entries start with [0xINDEX].
            if content.peek(Ident) {
                let ident: Ident = content.fork().parse()?;
                if ident == "sdo_server" {
                    sdo_servers.push(content.call(parse_sdo_server_def)?);
                } else {
                    pdos.push(content.call(parse_pdo_def)?);
                }
            } else {
                entries.push(content.call(parse_entry)?);
            }
        }

        let def = OdDefinition {
            vis,
            name,
            entries,
            pdos,
            sdo_servers,
            export_eds_path,
            use_alloc,
            validate_write_fn,
        };
        def.validate()?;
        Ok(def)
    }
}

fn parse_entry(input: ParseStream) -> Result<OdEntry> {
    // Parse [0xINDEX]
    let index_content;
    bracketed!(index_content in input);
    let index_lit: LitInt = index_content.parse()?;
    let index: u16 = index_lit
        .base10_parse()
        .map_err(|_| syn::Error::new(index_lit.span(), "expected u16 index"))?;

    // Parse name
    let name: Ident = input.parse()?;

    // Check if it's a record/array
    if input.peek(Token![:]) && !input.peek2(Token![:]) {
        input.parse::<Token![:]>()?;

        // Check for "record" or "array" keyword
        if input.peek(Ident) {
            let type_or_kw: Ident = input.fork().parse()?;
            if type_or_kw == "record" {
                input.parse::<Ident>()?; // consume the keyword

                let sub_content;
                braced!(sub_content in input);

                let mut subs = Vec::new();
                while !sub_content.is_empty() {
                    subs.push(sub_content.call(parse_sub_entry)?);
                }

                input.parse::<Token![;]>()?;

                return Ok(OdEntry {
                    index,
                    name,
                    kind: EntryKind::Record(subs),
                });
            } else if type_or_kw == "array" {
                input.parse::<Ident>()?; // consume "array"

                // Parse <Type, Count>
                input.parse::<Token![<]>()?;
                let element_type: Ident = input.parse()?;
                input.parse::<Token![,]>()?;
                let count_lit: LitInt = input.parse()?;
                let count: usize = count_lit.base10_parse().map_err(|_| {
                    syn::Error::new(count_lit.span(), "expected array count (usize)")
                })?;
                if !(1..=254).contains(&count) {
                    return Err(syn::Error::new(
                        count_lit.span(),
                        "array count must be in 1..=254",
                    ));
                }
                if type_size(&element_type.to_string()).is_none() {
                    return Err(syn::Error::new(
                        element_type.span(),
                        "array elements must have a supported fixed size",
                    ));
                }
                input.parse::<Token![>]>()?;

                input.parse::<Token![,]>()?;

                // Parse access type
                let access_ident: Ident = input.parse()?;
                let access = match access_ident.to_string().as_str() {
                    "ro" => AccessKind::Ro,
                    "rw" => AccessKind::Rw,
                    "wo" => AccessKind::Wo,
                    other => {
                        return Err(syn::Error::new(
                            access_ident.span(),
                            format!("unknown access type `{other}`, expected ro, rw, or wo"),
                        ));
                    }
                };

                // Optional: pdo flag
                let pdo_mappable = if input.peek(Token![,]) {
                    input.parse::<Token![,]>()?;
                    let flag: Ident = input.parse()?;
                    if flag == "pdo" {
                        true
                    } else {
                        return Err(syn::Error::new(flag.span(), "expected `pdo`"));
                    }
                } else {
                    false
                };

                input.parse::<Token![;]>()?;

                return Ok(OdEntry {
                    index,
                    name,
                    kind: EntryKind::Array(ArrayDef {
                        element_type,
                        element_capacity: None,
                        count,
                        access,
                        pdo_mappable,
                    }),
                });
            }
        }

        // It's a VAR: type = default, access[, pdo];
        let var = parse_var_def(input)?;
        input.parse::<Token![;]>()?;

        Ok(OdEntry {
            index,
            name,
            kind: EntryKind::Var(var),
        })
    } else {
        return Err(input.error("expected `:` after entry name"));
    }
}

fn parse_sub_entry(input: ParseStream) -> Result<SubEntry> {
    // Parse [SUBINDEX]
    let sub_content;
    bracketed!(sub_content in input);
    let sub_lit: LitInt = sub_content.parse()?;
    let subindex: u8 = sub_lit
        .base10_parse()
        .map_err(|_| syn::Error::new(sub_lit.span(), "expected u8 subindex"))?;

    let name: Ident = input.parse()?;
    input.parse::<Token![:]>()?;
    let var = parse_var_def(input)?;
    input.parse::<Token![;]>()?;

    Ok(SubEntry {
        subindex,
        name,
        var,
    })
}

/// Parse `tpdo[1](transmission_type = 255, inhibit_time = 500) { button, echo_out, };`
fn parse_pdo_def(input: ParseStream) -> Result<PdoDef> {
    let dir_ident: Ident = input.parse()?;
    let direction = match dir_ident.to_string().as_str() {
        "tpdo" => PdoDirection::Tpdo,
        "rpdo" => PdoDirection::Rpdo,
        other => {
            return Err(syn::Error::new(
                dir_ident.span(),
                format!("expected `tpdo` or `rpdo`, got `{other}`"),
            ));
        }
    };

    // Parse [N] — 1-indexed PDO number
    let num_content;
    bracketed!(num_content in input);
    let num_lit: LitInt = num_content.parse()?;
    let number: u16 = num_lit
        .base10_parse()
        .map_err(|_| syn::Error::new(num_lit.span(), "expected PDO number 1-512"))?;
    if number < 1 || number > 512 {
        return Err(syn::Error::new(num_lit.span(), "PDO number must be 1-512"));
    }

    // Parse optional (key = value, ...) parameters
    let mut cob_id = None;
    let mut transmission_type: u8 = 255;
    let mut inhibit_time: u16 = 0;
    let mut event_timer: u16 = 0;
    let mut mapping = MappingKind::Immutable;

    if input.peek(syn::token::Paren) {
        let params;
        parenthesized!(params in input);
        while !params.is_empty() {
            let key: Ident = params.parse()?;
            params.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "cob_id" => {
                    cob_id = Some(parse_cob_id_spec(&params)?);
                }
                "transmission_type" => {
                    transmission_type = parse_transmission_type(&params)?;
                    if direction == PdoDirection::Rpdo
                        && (transmission_type == 252 || transmission_type == 253)
                    {
                        return Err(syn::Error::new(
                            key.span(),
                            "RTR transmission types (252/253) are TPDO-only (CiA 301)",
                        ));
                    }
                }
                "inhibit_time" => {
                    if direction == PdoDirection::Rpdo {
                        return Err(syn::Error::new(
                            key.span(),
                            "inhibit_time applies to TPDOs only (CiA 301: RPDO comm param sub 3 is not used)",
                        ));
                    }
                    inhibit_time = parse_time_value(&params, &INHIBIT_TIME_SPEC)?;
                }
                "event_timer" => {
                    if direction == PdoDirection::Rpdo {
                        return Err(syn::Error::new(
                            key.span(),
                            "for RPDOs use `deadline = ...`: CiA 301 defines the receive-side \
                             event timer (comm param sub 5) as deadline monitoring — the maximum \
                             allowed interval between receptions, not a transmission period",
                        ));
                    }
                    event_timer = parse_time_value(&params, &EVENT_TIMER_SPEC)?;
                }
                "deadline" => {
                    if direction == PdoDirection::Tpdo {
                        return Err(syn::Error::new(
                            key.span(),
                            "for TPDOs use `event_timer = ...` (transmission period); \
                             `deadline` is the RPDO-side reception monitoring parameter",
                        ));
                    }
                    event_timer = parse_time_value(&params, &DEADLINE_SPEC)?;
                }
                "mapping" => {
                    let kw: Ident = params.parse().map_err(|_| {
                        params.error(
                            "expected `mapping = mutable`, `mapping = mutable(max = N)`, or `mapping = immutable`",
                        )
                    })?;
                    mapping = match kw.to_string().as_str() {
                        "mutable" => {
                            let max = if params.peek(syn::token::Paren) {
                                let max_content;
                                parenthesized!(max_content in params);
                                let key: Ident = max_content.parse()?;
                                if key != "max" {
                                    return Err(syn::Error::new(
                                        key.span(),
                                        format!("unknown mutable mapping option `{key}`, expected `max`"),
                                    ));
                                }
                                max_content.parse::<Token![=]>()?;
                                let max_lit: LitInt = max_content.parse()?;
                                let max_val: u8 = max_lit.base10_parse().map_err(|_| {
                                    syn::Error::new(
                                        max_lit.span(),
                                        format!("expected `max` in 1..={PDO_MAX_MAPPINGS}"),
                                    )
                                })?;
                                if max_val == 0 || max_val as usize > PDO_MAX_MAPPINGS {
                                    return Err(syn::Error::new(
                                        max_lit.span(),
                                        format!("mutable mapping `max` must be in 1..={PDO_MAX_MAPPINGS}"),
                                    ));
                                }
                                max_val
                            } else {
                                DEFAULT_MUTABLE_PDO_MAPPINGS
                            };
                            MappingKind::Mutable { max }
                        }
                        "immutable" => MappingKind::Immutable,
                        other => {
                            return Err(syn::Error::new(
                                kw.span(),
                                format!(
                                    "unknown mapping kind `{other}`, expected `mutable`, \
                                     `mutable(max = N)`, or `immutable` (the default)"
                                ),
                            ));
                        }
                    };
                }
                other => {
                    let expected = match direction {
                        PdoDirection::Tpdo => {
                            "cob_id, transmission_type, inhibit_time, event_timer, or mapping"
                        }
                        PdoDirection::Rpdo => "cob_id, transmission_type, deadline, or mapping",
                    };
                    return Err(syn::Error::new(
                        key.span(),
                        format!("unknown PDO parameter `{other}`, expected {expected}"),
                    ));
                }
            }
            if params.peek(Token![,]) {
                params.parse::<Token![,]>()?;
            }
        }
    }

    // Parse { field, field, ... }
    let mapping_content;
    braced!(mapping_content in input);
    let mut mappings = Vec::new();
    while !mapping_content.is_empty() {
        let field: Ident = mapping_content.parse()?;
        mappings.push(PdoMappingDef {
            field_name: field,
            bit_length: None,
            raw_mapping: None,
        });
        if mapping_content.peek(Token![,]) {
            mapping_content.parse::<Token![,]>()?;
        }
    }
    if mappings.len() > PDO_MAX_MAPPINGS {
        return Err(syn::Error::new(
            mappings[PDO_MAX_MAPPINGS].field_name.span(),
            "a classic CANopen PDO can map at most 64 one-bit objects",
        ));
    }
    if let MappingKind::Mutable { max } = mapping {
        if mappings.len() > max as usize {
            return Err(syn::Error::new(
                mappings[max as usize].field_name.span(),
                format!(
                    "{dir_ident}[{number}] has {} default mappings, which exceeds its mutable \
                     capacity `max = {max}`; raise `mapping = mutable(max = {})`",
                    mappings.len(),
                    mappings.len()
                ),
            ));
        }
    }

    input.parse::<Token![;]>()?;

    if number > 4 && cob_id.is_none() {
        return Err(syn::Error::new(
            num_lit.span(),
            format!(
                "{dir_ident}[{number}] is beyond the pre-defined connection set (PDO 1-4) and \
                 has no default COB-ID; specify one explicitly: \
                 `cob_id = 0x...` (fixed) or `cob_id = node_id + 0x...` (per-node)"
            ),
        ));
    }

    Ok(PdoDef {
        direction,
        number,
        cob_id,
        transmission_type,
        inhibit_time,
        event_timer,
        mapping,
        mappings,
    })
}

/// Parse a COB-ID spec: either a literal 11-bit COB-ID (`0x640`) or a
/// node-relative expression (`node_id + 0x40`). Shared by PDO `cob_id` and SDO
/// server `cob_rx`/`cob_tx`.
fn parse_cob_id_spec(input: ParseStream) -> Result<CobIdSpec> {
    if input.peek(Ident) {
        // node-relative: `node_id + 0x40`
        let ident: Ident = input.parse()?;
        if ident != "node_id" {
            return Err(syn::Error::new(
                ident.span(),
                "expected `node_id + <base>` or a literal COB-ID",
            ));
        }
        input.parse::<Token![+]>()?;
        let val: LitInt = input.parse()?;
        let base: u32 = val.base10_parse()?;
        // Node IDs go up to 127; base + node_id must stay 11-bit.
        if base == 0 || base + 127 > 0x7FF {
            return Err(syn::Error::new(
                val.span(),
                "node-relative base must be 0x001-0x780 \
                 (base + node_id must fit an 11-bit CAN ID)",
            ));
        }
        Ok(CobIdSpec::NodeRelative(base))
    } else {
        let val: LitInt = input.parse()?;
        let raw: u32 = val.base10_parse()?;
        if raw == 0 || raw > 0x7FF {
            return Err(syn::Error::new(
                val.span(),
                "COB-ID must be an 11-bit CAN ID (0x001-0x7FF)",
            ));
        }
        Ok(CobIdSpec::Absolute(raw))
    }
}

/// Parse `sdo_server[2](cob_rx = 0x640, cob_tx = 0x5C0);`.
fn parse_sdo_server_def(input: ParseStream) -> Result<SdoServerDef> {
    let kw: Ident = input.parse()?; // `sdo_server`

    // Parse [N] — 1-indexed server number (2..=128; 1 is the implicit default).
    let num_content;
    bracketed!(num_content in input);
    let num_lit: LitInt = num_content.parse()?;
    let number: u16 = num_lit
        .base10_parse()
        .map_err(|_| syn::Error::new(num_lit.span(), "expected SDO server number 2-128"))?;
    if number < 2 || number > 128 {
        return Err(syn::Error::new(
            num_lit.span(),
            "SDO server number must be 2-128; server 1 is the implicit default \
             (0x1200, predefined COB-IDs 0x600/0x580 + node_id)",
        ));
    }

    let params;
    parenthesized!(params in input);
    let mut cob_rx = None;
    let mut cob_tx = None;
    while !params.is_empty() {
        let key: Ident = params.parse()?;
        params.parse::<Token![=]>()?;
        match key.to_string().as_str() {
            "cob_rx" => cob_rx = Some(parse_cob_id_spec(&params)?),
            "cob_tx" => cob_tx = Some(parse_cob_id_spec(&params)?),
            other => {
                return Err(syn::Error::new(
                    key.span(),
                    format!(
                        "unknown sdo_server parameter `{other}`, expected `cob_rx` or `cob_tx`"
                    ),
                ));
            }
        }
        if params.peek(Token![,]) {
            params.parse::<Token![,]>()?;
        }
    }
    input.parse::<Token![;]>()?;

    let cob_rx =
        cob_rx.ok_or_else(|| syn::Error::new(kw.span(), "sdo_server requires `cob_rx = ...`"))?;
    let cob_tx =
        cob_tx.ok_or_else(|| syn::Error::new(kw.span(), "sdo_server requires `cob_tx = ...`"))?;

    // COB-ID uniqueness (rx vs tx, cross-server, and vs the default server) is
    // checked comprehensively in codegen, where every server is visible and the
    // default server's node-relative COB-IDs can be compared too.

    Ok(SdoServerDef {
        number,
        cob_rx,
        cob_tx,
    })
}

/// Parse a transmission type: either a raw CiA 301 value (`255`) or a keyword
/// (`event_driven`, `event_driven_manufacturer`, `sync_acyclic`,
/// `sync_cyclic(N)`, `rtr_sync`, `rtr_event`).
fn parse_transmission_type(input: ParseStream) -> Result<u8> {
    if input.peek(LitInt) {
        let lit: LitInt = input.parse()?;
        let raw: u8 = lit.base10_parse()?;
        if (241..=251).contains(&raw) {
            return Err(syn::Error::new(
                lit.span(),
                format!(
                    "transmission type {raw} is reserved (CiA 301); valid values are 0 (sync acyclic), 1-240 (sync cyclic), 252/253 (RTR), 254/255 (event-driven)"
                ),
            ));
        }
        return Ok(raw);
    }

    let kw: Ident = input.parse().map_err(|_| {
        input.error("expected a transmission type: raw value (e.g. 255) or keyword (event_driven, sync_acyclic, sync_cyclic(N), rtr_sync, rtr_event)")
    })?;
    match kw.to_string().as_str() {
        "event_driven" => Ok(255),
        "event_driven_manufacturer" => Ok(254),
        "rtr_event" => Ok(253),
        "rtr_sync" => Ok(252),
        "sync_acyclic" => Ok(0),
        "sync_cyclic" => {
            let n_content;
            parenthesized!(n_content in input);
            let n_lit: LitInt = n_content.parse()?;
            let n: u8 = n_lit.base10_parse()?;
            if !(1..=240).contains(&n) {
                return Err(syn::Error::new(
                    n_lit.span(),
                    "sync_cyclic(N): N must be 1..=240 (send every N SYNCs)",
                ));
            }
            Ok(n)
        }
        other => Err(syn::Error::new(
            kw.span(),
            format!(
                "unknown transmission type `{other}`, expected event_driven, event_driven_manufacturer, sync_acyclic, sync_cyclic(N), rtr_sync, rtr_event, or a raw CiA 301 value"
            ),
        )),
    }
}

/// How a DSL time parameter maps to its CiA 301 wire representation.
struct TimeSpec {
    /// Parameter name for error messages.
    param: &'static str,
    /// Size of one wire unit in nanoseconds.
    unit_ns: u64,
    /// Human-readable wire unit for error messages.
    unit_name: &'static str,
}

static INHIBIT_TIME_SPEC: TimeSpec = TimeSpec {
    param: "inhibit_time",
    unit_ns: 100_000, // 100 µs
    unit_name: "100µs",
};

static EVENT_TIMER_SPEC: TimeSpec = TimeSpec {
    param: "event_timer",
    unit_ns: 1_000_000, // 1 ms
    unit_name: "1ms",
};

/// RPDO deadline monitoring — same wire field as the event timer (comm param
/// sub 5, ms units), spec-named "event timer" but exposed as `deadline` in
/// the DSL because that is its CiA 301-defined receive-side function.
static DEADLINE_SPEC: TimeSpec = TimeSpec {
    param: "deadline",
    unit_ns: 1_000_000, // 1 ms
    unit_name: "1ms",
};

/// Parse a time parameter value. Accepts either a raw integer in the CiA 301
/// wire unit (spec-exact, quirks included) or a unit-suffixed literal:
/// `500` (raw), `50ms`, `100us`, `0.1s`.
fn parse_time_value(input: ParseStream, spec: &TimeSpec) -> Result<u16> {
    let lit: syn::Lit = input.parse()?;

    let (value_ns, span) = match &lit {
        syn::Lit::Int(li) => {
            match li.suffix() {
                // Raw value: spec wire units, passed through unchanged.
                "" => return li.base10_parse::<u16>(),
                suffix => {
                    let v: u64 = li.base10_parse()?;
                    let ns = v
                        .checked_mul(suffix_to_ns(suffix, li.span(), spec)?)
                        .ok_or_else(|| syn::Error::new(li.span(), "time value overflows"))?;
                    (ns as f64, li.span())
                }
            }
        }
        syn::Lit::Float(lf) => {
            let suffix = lf.suffix();
            if suffix.is_empty() {
                return Err(syn::Error::new(
                    lf.span(),
                    format!(
                        "float {} values need a unit suffix (us, ms, s), e.g. `{} = 0.1s`; \
                         raw {} units must be integers",
                        spec.param, spec.param, spec.unit_name
                    ),
                ));
            }
            let v: f64 = lf.base10_parse()?;
            (v * suffix_to_ns(suffix, lf.span(), spec)? as f64, lf.span())
        }
        other => {
            return Err(syn::Error::new_spanned(
                other,
                format!(
                    "expected a time value: raw integer in {} units, or a suffixed literal like 50ms or 0.1s",
                    spec.unit_name
                ),
            ));
        }
    };

    let units = value_ns / spec.unit_ns as f64;
    let rounded = units.round();
    if (units - rounded).abs() > 1e-6 {
        return Err(syn::Error::new(
            span,
            format!(
                "{} value is not representable: CiA 301 stores {} in {} units",
                spec.param, spec.param, spec.unit_name
            ),
        ));
    }
    if rounded < 0.0 || rounded > u16::MAX as f64 {
        let max_s = u16::MAX as f64 * spec.unit_ns as f64 / 1e9;
        return Err(syn::Error::new(
            span,
            format!(
                "{} value out of range: maximum is {}s (u16 in {} units)",
                spec.param, max_s, spec.unit_name
            ),
        ));
    }
    Ok(rounded as u16)
}

fn suffix_to_ns(suffix: &str, span: proc_macro2::Span, spec: &TimeSpec) -> Result<u64> {
    match suffix {
        "us" => Ok(1_000),
        "ms" => Ok(1_000_000),
        "s" => Ok(1_000_000_000),
        other => Err(syn::Error::new(
            span,
            format!(
                "unknown time unit `{other}` for {}, expected us, ms, or s \
                 (or an unsuffixed integer in raw {} units)",
                spec.param, spec.unit_name
            ),
        )),
    }
}

fn parse_var_def(input: ParseStream) -> Result<VarDef> {
    let type_name: Ident = input.parse()?;

    // Optional capacity: <N> for parameterized types (visible_string<32>, domain<1024>, etc.)
    let capacity = if input.peek(Token![<]) {
        input.parse::<Token![<]>()?;
        let cap_lit: LitInt = input.parse()?;
        let cap: usize = cap_lit
            .base10_parse()
            .map_err(|_| syn::Error::new(cap_lit.span(), "expected capacity (usize)"))?;
        input.parse::<Token![>]>()?;
        Some(cap)
    } else {
        None
    };

    // Optional default value: = expr
    let default_value = if input.peek(Token![=]) {
        input.parse::<Token![=]>()?;
        let expr: syn::Expr = input.parse()?;
        input.parse::<Token![,]>()?;
        Some(expr)
    } else {
        input.parse::<Token![,]>()?;
        None
    };

    // Parse access type (`const` is a Rust keyword, so accept keywords too)
    let access_ident: Ident = input.call(syn::ext::IdentExt::parse_any)?;
    let access = match access_ident.to_string().as_str() {
        "ro" => AccessKind::Ro,
        "rw" => AccessKind::Rw,
        "wo" => AccessKind::Wo,
        "const" => AccessKind::Const,
        other => {
            return Err(syn::Error::new(
                access_ident.span(),
                format!("unknown access type `{other}`, expected ro, rw, wo, or const"),
            ));
        }
    };

    // Optional flags: pdo, external, snapshot, versioned, const
    let mut pdo_mappable = false;
    let mut external = false;
    let mut upload_policy = UploadPolicySpec::Default;
    while input.peek(Token![,]) {
        input.parse::<Token![,]>()?;
        let flag: Ident = input.call(syn::ext::IdentExt::parse_any)?;
        match flag.to_string().as_str() {
            "pdo" => pdo_mappable = true,
            "external" => external = true,
            "snapshot" => upload_policy = UploadPolicySpec::Snapshot,
            "versioned" => upload_policy = UploadPolicySpec::Versioned,
            "const" => upload_policy = UploadPolicySpec::Const,
            other => {
                return Err(syn::Error::new(
                    flag.span(),
                    format!(
                        "unknown entry flag `{other}`, expected `pdo`, `external`, `snapshot`, `versioned`, or `const`"
                    ),
                ));
            }
        }
    }

    if external && pdo_mappable {
        return Err(syn::Error::new(
            type_name.span(),
            "external objects cannot be PDO-mappable (RFC §6.5, §7.4)",
        ));
    }
    if external && default_value.is_some() {
        return Err(syn::Error::new(
            type_name.span(),
            "external objects have no OD storage and cannot specify a default value (RFC §7.4)",
        ));
    }

    Ok(VarDef {
        type_name,
        capacity,
        default_value,
        access,
        pdo_mappable,
        external,
        upload_policy,
    })
}

/// Map DSL type names to canopen DataType variants.
pub fn type_to_datatype(ty: &str) -> Option<&'static str> {
    match ty {
        "bool" => Some("Boolean"),
        "u8" => Some("U8"),
        "u16" => Some("U16"),
        "u32" => Some("U32"),
        "u64" => Some("U64"),
        "i8" => Some("I8"),
        "i16" => Some("I16"),
        "i24" => Some("I24"),
        "u24" => Some("U24"),
        "i32" => Some("I32"),
        "i64" => Some("I64"),
        "f32" => Some("Real32"),
        "f64" => Some("Real64"),
        "visible_string" => Some("VisibleString"),
        "octet_string" => Some("OctetString"),
        "domain" => Some("Domain"),
        _ => None,
    }
}

/// Map DSL type names to byte sizes. Returns None for variable-length types.
pub fn type_size(ty: &str) -> Option<usize> {
    match ty {
        "bool" | "u8" | "i8" => Some(1),
        "u16" | "i16" => Some(2),
        "i24" | "u24" => Some(3),
        "u32" | "i32" | "f32" => Some(4),
        "u64" | "i64" | "f64" => Some(8),
        _ => None,
    }
}

/// Rust representation type for a DSL scalar type. Differs from the DSL name
/// only for the 24-bit CANopen types, which have no native Rust equivalent:
/// `i24` is stored as `i32`, `u24` as `u32` (3 bytes on the wire).
pub fn rust_repr_type(ty: &proc_macro2::Ident) -> proc_macro2::TokenStream {
    match ty.to_string().as_str() {
        "i24" => quote::quote!(i32),
        "u24" => quote::quote!(u32),
        _ => quote::quote!(#ty),
    }
}

/// Returns true if the type is variable-length (needs capacity parameter).
pub fn is_variable_length_type(ty: &str) -> bool {
    matches!(ty, "visible_string" | "octet_string" | "domain")
}

impl OdDefinition {
    /// Structural checks shared by the inline DSL and EDS import: every OD
    /// address must have exactly one owner, and statically mapped PDO
    /// entries must be accessible in the PDO's direction.
    pub fn validate(&self) -> Result<()> {
        use std::collections::HashMap;

        let mut owners: HashMap<u16, &Ident> = HashMap::new();
        for entry in &self.entries {
            if let Some(previous) = owners.insert(entry.index, &entry.name) {
                return Err(syn::Error::new(
                    entry.name.span(),
                    format!(
                        "index 0x{:04X} is already declared by `{previous}`",
                        entry.index
                    ),
                ));
            }
            if let EntryKind::Record(subs) = &entry.kind {
                let mut seen = std::collections::HashSet::new();
                for sub in subs {
                    if sub.subindex == 0 {
                        return Err(syn::Error::new(
                            sub.name.span(),
                            "record sub-index 0 is generated (highest sub-index supported); \
                             declare sub-indices from 1",
                        ));
                    }
                    if !seen.insert(sub.subindex) {
                        return Err(syn::Error::new(
                            sub.name.span(),
                            format!(
                                "sub-index {} of 0x{:04X} is declared twice",
                                sub.subindex, entry.index
                            ),
                        ));
                    }
                }
            }
            // Validate standard stack-owned object shapes & access types (RFC §6.1).
            match entry.index {
                0x1001 => match &entry.kind {
                    EntryKind::Var(v)
                        if v.type_name == "u8"
                            && matches!(v.access, AccessKind::Ro | AccessKind::Const) => {}
                    _ => {
                        return Err(syn::Error::new(
                            entry.name.span(),
                            "0x1001 (error register) is stack-owned and must be a `u8` VAR with `ro` or `const` access",
                        ));
                    }
                },
                0x1018 => match &entry.kind {
                    EntryKind::Record(subs)
                        if !subs.is_empty()
                            && subs.iter().all(|s| {
                                (1..=4).contains(&s.subindex)
                                    && s.var.type_name == "u32"
                                    && matches!(s.var.access, AccessKind::Ro | AccessKind::Const)
                            }) => {}
                    _ => {
                        return Err(syn::Error::new(
                            entry.name.span(),
                            "0x1018 (identity) is stack-owned and must be a record of `u32` subindices 1..=4 with `ro` or `const` access",
                        ));
                    }
                },
                0x1005 | 0x1006 | 0x1007 | 0x1014 => match &entry.kind {
                    EntryKind::Var(v) if v.type_name == "u32" => {}
                    _ => {
                        return Err(syn::Error::new(
                            entry.name.span(),
                            format!("0x{:04X} is stack-owned and must be a `u32` VAR", entry.index),
                        ));
                    }
                },
                0x1015 | 0x1017 => match &entry.kind {
                    EntryKind::Var(v) if v.type_name == "u16" => {}
                    _ => {
                        return Err(syn::Error::new(
                            entry.name.span(),
                            format!("0x{:04X} is stack-owned and must be a `u16` VAR", entry.index),
                        ));
                    }
                },
                0x1019 => match &entry.kind {
                    EntryKind::Var(v) if v.type_name == "u8" => {}
                    _ => {
                        return Err(syn::Error::new(
                            entry.name.span(),
                            "0x1019 (SYNC counter overflow) is stack-owned and must be a `u8` VAR",
                        ));
                    }
                },
                0x1016 => match &entry.kind {
                    EntryKind::Array(a) if a.element_type == "u32" => {}
                    EntryKind::Record(subs)
                        if subs.iter().all(|s| s.var.type_name == "u32") => {}
                    _ => {
                        return Err(syn::Error::new(
                            entry.name.span(),
                            "0x1016 (consumer heartbeat time) is stack-owned and must be an array or record of `u32`",
                        ));
                    }
                },
                _ => {}
            }
        }

        let mut generated: Vec<(u16, String)> = vec![
            (0x1021, "the generated Store EDS object".into()),
            (0x1022, "the generated Store Format object".into()),
        ];
        for pdo in &self.pdos {
            if let Some(spec) = pdo.cob_id {
                let (raw, max_id) = match spec {
                    CobIdSpec::Absolute(raw) => (raw, 0x7FF),
                    CobIdSpec::NodeRelative(raw) => (raw, 0x7FE),
                };
                if raw & 0x3FFF_FFFF > max_id {
                    return Err(syn::Error::new(
                        self.name.span(),
                        format!(
                            "PDO {} has an unsupported standard CAN COB-ID: {raw:#010X}",
                            pdo.number
                        ),
                    ));
                }
            }
            let (comm, map, label) = match pdo.direction {
                PdoDirection::Tpdo => (0x1800, 0x1A00, "tpdo"),
                PdoDirection::Rpdo => (0x1400, 0x1600, "rpdo"),
            };
            let offset = pdo.number - 1;
            generated.push((comm + offset, format!("{label}[{}] communication", pdo.number)));
            generated.push((map + offset, format!("{label}[{}] mapping", pdo.number)));
        }
        for server in &self.sdo_servers {
            generated.push((
                0x1200 + server.number - 1,
                format!("sdo_server[{}]", server.number),
            ));
        }
        for (index, what) in generated {
            if let Some(name) = owners.get(&index) {
                return Err(syn::Error::new(
                    name.span(),
                    format!("index 0x{index:04X} is generated for {what}; remove `{name}`"),
                ));
            }
        }

        for pdo in &self.pdos {
            if matches!(pdo.transmission_type, 252 | 253) {
                let label = match pdo.direction {
                    PdoDirection::Tpdo => "tpdo",
                    PdoDirection::Rpdo => "rpdo",
                };
                return Err(syn::Error::new(
                    proc_macro2::Span::call_site(),
                    format!(
                        "{label}[{}]: RTR transmission types (252/253) are not supported \
                         (the CAN frame type and transports carry no remote frames); \
                         use sync_acyclic, sync_cyclic(N) or event_driven",
                        pdo.number
                    ),
                ));
            }
        }

        for pdo in &self.pdos {
            for mapping in &pdo.mappings {
                if let Some(raw) = mapping.raw_mapping {
                    let idx = (raw >> 16) as u16;
                    if is_stack_index(idx)
                        && !(pdo.direction == PdoDirection::Tpdo && idx == 0x1001)
                    {
                        return Err(syn::Error::new(
                            mapping.field_name.span(),
                            format!(
                                "stack object 0x{idx:04X} cannot be mapped into {}[{}] (RFC §6.5)",
                                match pdo.direction {
                                    PdoDirection::Tpdo => "tpdo",
                                    PdoDirection::Rpdo => "rpdo",
                                },
                                pdo.number
                            ),
                        ));
                    }
                    continue;
                }
                let Some((idx, access)) = self.find_var_index_and_access(&mapping.field_name) else {
                    continue; // unknown fields are reported by codegen
                };
                if is_stack_index(idx) && !(pdo.direction == PdoDirection::Tpdo && idx == 0x1001) {
                    return Err(syn::Error::new(
                        mapping.field_name.span(),
                        format!(
                            "stack object `{}` (0x{idx:04X}) cannot be mapped into {}[{}] (RFC §6.5)",
                            mapping.field_name,
                            match pdo.direction {
                                PdoDirection::Tpdo => "tpdo",
                                PdoDirection::Rpdo => "rpdo",
                            },
                            pdo.number
                        ),
                    ));
                }
                let bad = match pdo.direction {
                    PdoDirection::Rpdo => matches!(access, AccessKind::Ro | AccessKind::Const),
                    PdoDirection::Tpdo => access == AccessKind::Wo,
                };
                if bad {
                    let (label, need) = match pdo.direction {
                        PdoDirection::Rpdo => ("rpdo", "writable (`rw` or `wo`)"),
                        PdoDirection::Tpdo => ("tpdo", "readable (`ro`, `rw` or `const`)"),
                    };
                    return Err(syn::Error::new(
                        mapping.field_name.span(),
                        format!(
                            "{label}[{}] maps `{}`, which must be {need}",
                            pdo.number, mapping.field_name
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    fn find_var_index_and_access(&self, field: &Ident) -> Option<(u16, AccessKind)> {
        self.entries.iter().find_map(|entry| match &entry.kind {
            EntryKind::Var(var) if entry.name == *field => Some((entry.index, var.access)),
            EntryKind::Record(subs) => subs
                .iter()
                .find(|sub| sub.name == *field)
                .map(|sub| (entry.index, sub.var.access)),
            _ => None,
        })
    }
}

#[cfg(test)]
mod validation_tests {
    use super::OdDefinition;

    fn error(src: &str) -> String {
        match syn::parse_str::<OdDefinition>(src) {
            Ok(_) => panic!("accepted:\n{src}"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn array_requires_a_supported_fixed_size_type_and_a_valid_count() {
        for count in [0, 255, 256, 300] {
            let source = format!("pub struct S {{ [0x2000] a: array<u32, {count}>, rw; }}");
            assert!(error(&source).contains("1..=254"));
        }
        assert!(
            error("pub struct S { [0x2000] a: array<visible_string, 4>, ro; }")
                .contains("supported fixed size")
        );
    }

    #[test]
    fn duplicate_index_is_rejected() {
        let e = error("pub struct S { [0x2000] a: u8 = 1, rw; [0x2000] b: u16 = 2, rw; }");
        assert!(e.contains("already declared by `a`"), "{e}");
    }

    #[test]
    fn generated_indices_cannot_be_declared() {
        for (decl, needle) in [
            ("[0x1800] c: u8 = 7, rw; [0x6000] x: u8 = 0, ro, pdo; tpdo[1] { x, };", "tpdo[1] communication"),
            ("[0x1A00] c: u8 = 7, rw; [0x6000] x: u8 = 0, ro, pdo; tpdo[1] { x, };", "tpdo[1] mapping"),
            ("[0x1021] c: u8 = 7, ro;", "Store EDS"),
            ("[0x1201] c: u8 = 7, ro; sdo_server[2](cob_rx = 0x640, cob_tx = 0x5C0);", "sdo_server[2]"),
        ] {
            let e = error(&format!("pub struct S {{ {decl} }}"));
            assert!(e.contains(needle), "{decl}: {e}");
        }
    }

    #[test]
    fn record_sub0_and_duplicate_subs_are_rejected() {
        let e = error("pub struct S { [0x2000] r: record { [0] n: u8 = 1, ro; [1] a: u8 = 1, rw; }; }");
        assert!(e.contains("sub-index 0 is generated"), "{e}");
        let e = error("pub struct S { [0x2000] r: record { [1] a: u8 = 1, rw; [1] b: u8 = 1, rw; }; }");
        assert!(e.contains("declared twice"), "{e}");
    }

    #[test]
    fn pdo_mapping_direction_must_match_access() {
        let e = error("pub struct S { [0x6000] x: u8 = 0, ro, pdo; rpdo[1] { x, }; }");
        assert!(e.contains("must be writable"), "{e}");
        let e = error("pub struct S { [0x6000] x: u8 = 0, wo, pdo; tpdo[1] { x, }; }");
        assert!(e.contains("must be readable"), "{e}");
        assert!(syn::parse_str::<OdDefinition>(
            "pub struct S { [0x6000] x: u8 = 0, rw, pdo; rpdo[1] { x, }; tpdo[1] { x, }; }"
        )
        .is_ok());
    }

    #[test]
    fn rtr_transmission_types_are_rejected() {
        for tt in ["rtr_sync", "rtr_event", "252", "253"] {
            let e = error(&format!(
                "pub struct S {{ [0x6000] x: u8 = 0, ro, pdo; tpdo[1](transmission_type = {tt}) {{ x, }}; }}"
            ));
            assert!(e.contains("RTR transmission types"), "{tt}: {e}");
        }
    }
}
