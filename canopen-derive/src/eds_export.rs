use crate::dsl::*;
use std::fmt::Write;

/// Map Rust type names to CiA data type codes.
fn type_to_eds_code(ty: &str) -> u16 {
    match ty {
        "bool" => 0x0001,
        "i8" => 0x0002,
        "i16" => 0x0003,
        "i32" => 0x0004,
        "u8" => 0x0005,
        "u16" => 0x0006,
        "u32" => 0x0007,
        "i24" => 0x0010,
        "u24" => 0x0016,
        "f32" => 0x0008,
        "f64" => 0x0011,
        "visible_string" => 0x0009,
        "octet_string" => 0x000A,
        "domain" => 0x000F,
        "i64" => 0x0015,
        "u64" => 0x001B,
        _ => 0x0007,
    }
}

fn access_to_eds(access: AccessKind) -> &'static str {
    match access {
        AccessKind::Ro => "ro",
        AccessKind::Const => "const",
        AccessKind::Rw => "rw",
        AccessKind::Wo => "wo",
    }
}

struct FlatEdsEntry {
    index: u16,
    subindex: u8,
    name: String,
    type_name: String,
    default_value: String,
    access: AccessKind,
    pdo_mappable: bool,
}

fn flatten_for_eds(entries: &[OdEntry]) -> Vec<FlatEdsEntry> {
    let mut flat = Vec::new();
    for entry in entries {
        match &entry.kind {
            EntryKind::Var(var) => {
                let default_value = eds_default(var);
                flat.push(FlatEdsEntry {
                    index: entry.index,
                    subindex: 0,
                    name: entry.name.to_string(),
                    type_name: var.type_name.to_string(),
                    default_value,
                    access: var.access,
                    pdo_mappable: var.pdo_mappable,
                });
            }
            EntryKind::Record(subs) => {
                for sub in subs {
                    let default_value = eds_default(&sub.var);
                    flat.push(FlatEdsEntry {
                        index: entry.index,
                        subindex: sub.subindex,
                        name: sub.name.to_string(),
                        type_name: sub.var.type_name.to_string(),
                        default_value,
                        access: sub.var.access,
                        pdo_mappable: sub.var.pdo_mappable,
                    });
                }
            }
            EntryKind::Array(arr) => {
                for sub in 1..=arr.count {
                    flat.push(FlatEdsEntry {
                        index: entry.index,
                        subindex: sub as u8,
                        name: format!("{}_{sub}", entry.name),
                        type_name: arr.element_type.to_string(),
                        // Array elements are zero-initialised; variable-length
                        // elements start empty.
                        default_value: if arr.element_capacity.is_some() {
                            String::new()
                        } else {
                            "0".to_string()
                        },
                        access: arr.access,
                        pdo_mappable: arr.pdo_mappable,
                    });
                }
            }
        }
    }
    flat
}

/// Generate EDS file content from an OdDefinition.
pub fn generate_eds(
    od: &OdDefinition,
    all_mappings: &[Vec<crate::codegen::ResolvedMapping>],
) -> String {
    let flat = flatten_for_eds(&od.entries);
    let mut out = String::new();

    // FileInfo
    writeln!(out, "[FileInfo]").unwrap();
    writeln!(out, "FileName={}.eds", od.name).unwrap();
    writeln!(out, "FileVersion=1").unwrap();
    writeln!(out, "CreatedBy=canopen-rs (object_dictionary! macro)").unwrap();
    writeln!(out).unwrap();

    // DeviceInfo (CiA 306 §4.6.2). Identity numbers come from the 0x1018
    // defaults when they are plain literals; the bit rates and boot-up flag
    // describe what this stack implements (every rate is the driver's
    // business, so all are claimed; only the minimal boot-up is supported).
    let identity = |sub: u8| {
        flat.iter()
            .find(|f| f.index == 0x1018 && f.subindex == sub)
            .map(|f| f.default_value.clone())
            .unwrap_or_default()
    };
    let rx_count = od.pdos.iter().filter(|p| p.direction == PdoDirection::Rpdo).count();
    let tx_count = od.pdos.iter().filter(|p| p.direction == PdoDirection::Tpdo).count();
    writeln!(out, "[DeviceInfo]").unwrap();
    writeln!(out, "VendorName=").unwrap();
    writeln!(out, "VendorNumber={}", identity(1)).unwrap();
    writeln!(out, "ProductName={}", od.name).unwrap();
    writeln!(out, "ProductNumber={}", identity(2)).unwrap();
    writeln!(out, "RevisionNumber={}", identity(3)).unwrap();
    for rate in ["10", "20", "50", "125", "250", "500", "800", "1000"] {
        writeln!(out, "BaudRate_{rate}=1").unwrap();
    }
    writeln!(out, "SimpleBootUpMaster=0").unwrap();
    writeln!(out, "SimpleBootUpSlave=1").unwrap();
    writeln!(out, "Granularity=1").unwrap();
    writeln!(out, "DynamicChannelsSupported=0").unwrap();
    writeln!(out, "GroupMessaging=0").unwrap();
    writeln!(out, "NrOfRXPDO={rx_count}").unwrap();
    writeln!(out, "NrOfTXPDO={tx_count}").unwrap();
    writeln!(out, "LSS_Supported=1").unwrap();
    writeln!(out).unwrap();

    // Categorise indices
    let mut user_indices: Vec<u16> = od.entries.iter().map(|e| e.index).collect();
    user_indices.sort();
    user_indices.dedup();
    let mut pdo_indices = Vec::new();
    for pdo in &od.pdos {
        match pdo.direction {
            PdoDirection::Tpdo => {
                pdo_indices.push(0x1800 + (pdo.number - 1) as u16);
                pdo_indices.push(0x1A00 + (pdo.number - 1) as u16);
            }
            PdoDirection::Rpdo => {
                pdo_indices.push(0x1400 + (pdo.number - 1) as u16);
                pdo_indices.push(0x1600 + (pdo.number - 1) as u16);
            }
        }
    }
    pdo_indices.sort();
    pdo_indices.dedup();

    // Additional SDO server records (0x1201+).
    let mut sdo_indices: Vec<u16> = od
        .sdo_servers
        .iter()
        .map(|s| 0x1200 + (s.number - 1))
        .collect();
    sdo_indices.sort();
    sdo_indices.dedup();

    // CiA 306: only 0x1000, 0x1001 and 0x1018 are mandatory; every other
    // communication-profile object (including the generated PDO, SDO server
    // and 0x1021/0x1022 records) is optional.
    const MANDATORY: [u16; 3] = [0x1000, 0x1001, 0x1018];
    let mandatory: Vec<u16> = user_indices
        .iter()
        .copied()
        .filter(|i| MANDATORY.contains(i))
        .collect();
    let mut optional: Vec<u16> = user_indices
        .iter()
        .copied()
        .filter(|i| *i < 0x2000 && !MANDATORY.contains(i))
        .chain(pdo_indices.iter().copied())
        .chain(sdo_indices.iter().copied())
        .chain([0x1021, 0x1022])
        .collect();
    optional.sort();
    optional.dedup();
    let manufacturer: Vec<u16> = user_indices
        .iter()
        .copied()
        .filter(|i| *i >= 0x2000 && *i < 0x6000)
        .collect();
    let standardised: Vec<u16> = user_indices
        .iter()
        .copied()
        .filter(|i| *i >= 0x6000)
        .collect();

    // Write index lists
    write_index_list(&mut out, "MandatoryObjects", &mandatory);
    write_index_list(&mut out, "OptionalObjects", &optional);
    write_index_list(&mut out, "ManufacturerObjects", &manufacturer);
    if !standardised.is_empty() {
        write_index_list(&mut out, "StandardizedObjects", &standardised);
    }

    // Write each object
    for entry in &od.entries {
        match &entry.kind {
            EntryKind::Var(_) => {
                let fe = flat
                    .iter()
                    .find(|f| f.index == entry.index && f.subindex == 0)
                    .unwrap();
                writeln!(out, "[{:04X}]", entry.index).unwrap();
                write_var_props(&mut out, fe, 0x07);
                writeln!(out).unwrap();
            }
            EntryKind::Record(subs) => {
                let max_sub = subs.iter().map(|s| s.subindex).max().unwrap_or(0);

                // Main record section
                writeln!(out, "[{:04X}]", entry.index).unwrap();
                writeln!(out, "ParameterName={}", entry.name).unwrap();
                writeln!(out, "ObjectType=0x9").unwrap();
                writeln!(out, "SubNumber={}", subs.len() + 1).unwrap();
                writeln!(out).unwrap();

                // Sub 0: number of entries
                writeln!(out, "[{:04X}sub0]", entry.index).unwrap();
                writeln!(out, "ParameterName=Number of Entries").unwrap();
                writeln!(out, "ObjectType=0x7").unwrap();
                writeln!(out, "DataType=0x0005").unwrap();
                writeln!(out, "AccessType=ro").unwrap();
                writeln!(out, "DefaultValue={}", max_sub).unwrap();
                writeln!(out, "PDOMapping=0").unwrap();
                writeln!(out).unwrap();

                // Sub-entries
                for sub in subs {
                    let fe = flat
                        .iter()
                        .find(|f| f.index == entry.index && f.subindex == sub.subindex)
                        .unwrap();
                    writeln!(out, "[{:04X}sub{:X}]", entry.index, sub.subindex).unwrap();
                    write_var_props(&mut out, fe, 0x07);
                    writeln!(out).unwrap();
                }
            }
            EntryKind::Array(arr) => {
                // Main array section
                writeln!(out, "[{:04X}]", entry.index).unwrap();
                writeln!(out, "ParameterName={}", entry.name).unwrap();
                writeln!(out, "ObjectType=0x8").unwrap();
                writeln!(out, "SubNumber={}", arr.count + 1).unwrap();
                writeln!(out).unwrap();

                // Sub 0: number of entries
                writeln!(out, "[{:04X}sub0]", entry.index).unwrap();
                writeln!(out, "ParameterName=Number of Entries").unwrap();
                writeln!(out, "ObjectType=0x7").unwrap();
                writeln!(out, "DataType=0x0005").unwrap();
                writeln!(out, "AccessType=ro").unwrap();
                writeln!(out, "DefaultValue={}", arr.count).unwrap();
                writeln!(out, "PDOMapping=0").unwrap();
                writeln!(out).unwrap();

                // Sub-entries
                for sub in 1..=arr.count {
                    let fe = flat
                        .iter()
                        .find(|f| f.index == entry.index && f.subindex == sub as u8)
                        .unwrap();
                    writeln!(out, "[{:04X}sub{:X}]", entry.index, sub).unwrap();
                    write_var_props(&mut out, fe, 0x07);
                    writeln!(out).unwrap();
                }
            }
        }
    }

    for (pdo, mappings) in od.pdos.iter().zip(all_mappings) {
        write_pdo_eds(&mut out, pdo, mappings);
    }

    for s in &od.sdo_servers {
        write_sdo_server_eds(&mut out, s);
    }

    // The generated self-description objects. 0x1021's content is this file
    // (compressed), so it has no DefaultValue.
    writeln!(out, "[1021]").unwrap();
    writeln!(out, "ParameterName=Store EDS").unwrap();
    writeln!(out, "ObjectType=0x7").unwrap();
    writeln!(out, "DataType=0x000F").unwrap();
    writeln!(out, "AccessType=ro").unwrap();
    writeln!(out, "PDOMapping=0").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "[1022]").unwrap();
    writeln!(out, "ParameterName=Store Format").unwrap();
    writeln!(out, "ObjectType=0x7").unwrap();
    writeln!(out, "DataType=0x0005").unwrap();
    writeln!(out, "AccessType=ro").unwrap();
    writeln!(out, "DefaultValue=0x80").unwrap();
    writeln!(out, "PDOMapping=0").unwrap();
    writeln!(out).unwrap();

    out
}

/// Resolved-COB-ID default-value string for an EDS entry.
fn cob_id_spec_eds(spec: CobIdSpec) -> String {
    match spec {
        CobIdSpec::Absolute(id) => format!("0x{id:X}"),
        CobIdSpec::NodeRelative(base) => format!("$NODEID+0x{base:X}"),
    }
}

/// Write an additional SDO server parameter record (0x1201+). COB-IDs are
/// `ro` — const, non-remappable at runtime (see `_Tasks/additional-sdo-servers.md`).
fn write_sdo_server_eds(out: &mut String, s: &crate::dsl::SdoServerDef) {
    let idx = 0x1200 + (s.number - 1);
    write_record_header(out, idx, "SDO Server Parameter", 3);
    write_pdo_sub(
        out,
        idx,
        0,
        "Highest sub-index supported",
        0x0005,
        "ro",
        "2",
    );
    write_pdo_sub(
        out,
        idx,
        1,
        "COB-ID Client to Server (Receive SDO)",
        0x0007,
        "ro",
        &cob_id_spec_eds(s.cob_rx),
    );
    write_pdo_sub(
        out,
        idx,
        2,
        "COB-ID Server to Client (Transmit SDO)",
        0x0007,
        "ro",
        &cob_id_spec_eds(s.cob_tx),
    );
}

fn write_index_list(out: &mut String, section: &str, indices: &[u16]) {
    writeln!(out, "[{section}]").unwrap();
    writeln!(out, "SupportedObjects={}", indices.len()).unwrap();
    for (i, idx) in indices.iter().enumerate() {
        writeln!(out, "{}=0x{:04X}", i + 1, idx).unwrap();
    }
    writeln!(out).unwrap();
}

/// CiA 306 `DefaultValue` text for a DSL default, or empty (no default).
///
/// Literals and constant integer expressions (`-5`, `1 << 4`, `0x10 | 1`) are
/// evaluated; booleans become 0/1 and strings their raw text. Anything the
/// macro cannot evaluate (e.g. a path to a `const`) yields an empty value
/// rather than Rust source text, which no EDS consumer can read.
fn eds_default(var: &VarDef) -> String {
    let Some(expr) = var.default_value.as_ref() else {
        return String::new();
    };
    let ty = var.type_name.to_string();
    if let syn::Expr::Lit(syn::ExprLit { lit, .. }) = expr {
        match lit {
            syn::Lit::Str(s) => return s.value(),
            syn::Lit::Bool(b) => return if b.value { "1" } else { "0" }.into(),
            syn::Lit::Float(f) => return f.base10_digits().to_string(),
            _ => {}
        }
    }
    if ty == "f32" || ty == "f64" {
        if let syn::Expr::Call(call) = expr {
            if let syn::Expr::Path(function) = &*call.func {
                let segments = &function.path.segments;
                if function.qself.is_none()
                    && segments.len() == 2
                    && segments[0].ident == ty
                    && segments[1].ident == "from_bits"
                    && call.args.len() == 1
                {
                    if let Some(bits) = call.args.first().and_then(eval_int) {
                        return format!("0x{bits:X}");
                    }
                }
            }
        }
        if let Some(v) = eval_float(expr) {
            return format!("{v}");
        }
        return String::new();
    }
    // A plain decimal or hex literal keeps its spelling (minus `_` separators
    // and any type suffix); binary/octal literals and computed values are
    // written in decimal (negative) or hex.
    if let syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Int(i), .. }) = expr {
        let text = i.to_string();
        let text = text.trim_end_matches(i.suffix()).replace('_', "");
        if !text.starts_with("0b") && !text.starts_with("0o") {
            return text;
        }
    }
    match eval_int(expr) {
        Some(v) if v < 0 => v.to_string(),
        Some(v) => format!("0x{v:X}"),
        None => String::new(),
    }
}

fn eval_int(expr: &syn::Expr) -> Option<i128> {
    use syn::{BinOp, Expr, Lit, UnOp};
    Some(match expr {
        Expr::Lit(lit) => match &lit.lit {
            Lit::Int(i) => i.base10_parse::<i128>().ok()?,
            Lit::Bool(b) => b.value as i128,
            Lit::Byte(b) => b.value() as i128,
            _ => return None,
        },
        Expr::Paren(p) => eval_int(&p.expr)?,
        Expr::Group(g) => eval_int(&g.expr)?,
        Expr::Cast(c) => eval_int(&c.expr)?,
        Expr::Unary(u) => match u.op {
            UnOp::Neg(_) => -eval_int(&u.expr)?,
            UnOp::Not(_) => !eval_int(&u.expr)?,
            _ => return None,
        },
        Expr::Binary(b) => {
            let (l, r) = (eval_int(&b.left)?, eval_int(&b.right)?);
            match b.op {
                BinOp::Add(_) => l.checked_add(r)?,
                BinOp::Sub(_) => l.checked_sub(r)?,
                BinOp::Mul(_) => l.checked_mul(r)?,
                BinOp::Div(_) => l.checked_div(r)?,
                BinOp::Rem(_) => l.checked_rem(r)?,
                BinOp::BitOr(_) => l | r,
                BinOp::BitAnd(_) => l & r,
                BinOp::BitXor(_) => l ^ r,
                BinOp::Shl(_) => l.checked_shl(u32::try_from(r).ok()?)?,
                BinOp::Shr(_) => l.checked_shr(u32::try_from(r).ok()?)?,
                _ => return None,
            }
        }
        _ => return None,
    })
}

fn eval_float(expr: &syn::Expr) -> Option<f64> {
    use syn::{Expr, Lit, UnOp};
    match expr {
        Expr::Lit(lit) => match &lit.lit {
            Lit::Float(f) => f.base10_parse().ok(),
            Lit::Int(i) => i.base10_parse().ok(),
            _ => None,
        },
        Expr::Paren(p) => eval_float(&p.expr),
        Expr::Unary(u) if matches!(u.op, UnOp::Neg(_)) => eval_float(&u.expr).map(|v| -v),
        _ => None,
    }
}

fn write_var_props(out: &mut String, fe: &FlatEdsEntry, obj_type: u8) {
    writeln!(out, "ParameterName={}", fe.name).unwrap();
    writeln!(out, "ObjectType=0x{:X}", obj_type).unwrap();
    writeln!(out, "DataType=0x{:04X}", type_to_eds_code(&fe.type_name)).unwrap();
    writeln!(out, "AccessType={}", access_to_eds(fe.access)).unwrap();
    writeln!(
        out,
        "DefaultValue={}",
        fe.default_value
    )
    .unwrap();
    writeln!(out, "PDOMapping={}", if fe.pdo_mappable { 1 } else { 0 }).unwrap();
}

fn write_record_header(out: &mut String, index: u16, name: &str, sub_number: u8) {
    writeln!(out, "[{:04X}]", index).unwrap();
    writeln!(out, "ParameterName={name}").unwrap();
    writeln!(out, "ObjectType=0x9").unwrap();
    writeln!(out, "SubNumber={sub_number}").unwrap();
    writeln!(out).unwrap();
}

fn write_pdo_sub(
    out: &mut String,
    index: u16,
    subindex: u8,
    name: &str,
    data_type: u16,
    access: &str,
    default_value: &str,
) {
    writeln!(out, "[{:04X}sub{:X}]", index, subindex).unwrap();
    writeln!(out, "ParameterName={name}").unwrap();
    writeln!(out, "ObjectType=0x7").unwrap();
    writeln!(out, "DataType=0x{data_type:04X}").unwrap();
    writeln!(out, "AccessType={access}").unwrap();
    writeln!(out, "DefaultValue={default_value}").unwrap();
    writeln!(out, "PDOMapping=0").unwrap();
    writeln!(out).unwrap();
}

fn write_pdo_sub_limits(out: &mut String, low_limit: u8, high_limit: u8) {
    writeln!(out, "LowLimit={low_limit}").unwrap();
    writeln!(out, "HighLimit={high_limit}").unwrap();
}

fn predefined_pdo_cob_id(direction: PdoDirection, number: u16) -> String {
    debug_assert!(number <= 4, "PDOs >4 have no predefined COB-ID");
    let base = match direction {
        PdoDirection::Tpdo => 0x180 + 0x100 * (number - 1),
        PdoDirection::Rpdo => 0x200 + 0x100 * (number - 1),
    };
    format!("$NODEID+0x{base:X}")
}

fn pdo_cob_id_default(pdo: &PdoDef) -> String {
    match pdo.cob_id {
        Some(CobIdSpec::Absolute(cob_id)) => format!("0x{cob_id:X}"),
        Some(CobIdSpec::NodeRelative(base)) => format!("$NODEID+0x{base:X}"),
        None => predefined_pdo_cob_id(pdo.direction, pdo.number),
    }
}

fn write_pdo_eds(out: &mut String, pdo: &PdoDef, mappings: &[crate::codegen::ResolvedMapping]) {
    let (comm_base, map_base, prefix) = match pdo.direction {
        PdoDirection::Tpdo => (0x1800u16, 0x1A00u16, "TPDO"),
        PdoDirection::Rpdo => (0x1400u16, 0x1600u16, "RPDO"),
    };
    let comm_idx = comm_base + (pdo.number - 1) as u16;
    let map_idx = map_base + (pdo.number - 1) as u16;
    let is_tpdo = pdo.direction == PdoDirection::Tpdo;
    // TPDO comm params: sub 0-3 + 5; RPDO: sub 0-2 + 5 (event timer = deadline
    // monitoring; sub 3 inhibit time is not used for RPDOs per CiA 301).
    let (sub_number, highest_sub) = if is_tpdo { (5, "5") } else { (4, "5") };

    write_record_header(
        out,
        comm_idx,
        &format!("{prefix}{} Communication", pdo.number),
        sub_number,
    );
    write_pdo_sub(
        out,
        comm_idx,
        0,
        "Number of Entries",
        0x0005,
        "ro",
        highest_sub,
    );
    write_pdo_sub(
        out,
        comm_idx,
        1,
        "COB-ID",
        0x0007,
        "rw",
        &pdo_cob_id_default(pdo),
    );
    write_pdo_sub(
        out,
        comm_idx,
        2,
        "Transmission Type",
        0x0005,
        "rw",
        &format!("0x{:X}", pdo.transmission_type),
    );
    if is_tpdo {
        write_pdo_sub(
            out,
            comm_idx,
            3,
            "Inhibit Time",
            0x0006,
            "rw",
            &format!("0x{:X}", pdo.inhibit_time),
        );
    }
    // Sub 5 keeps the spec/EDS-conventional name "Event Timer" for tool
    // interop; on the RPDO side its function is deadline monitoring.
    write_pdo_sub(
        out,
        comm_idx,
        5,
        "Event Timer",
        0x0006,
        "rw",
        &format!("0x{:X}", pdo.event_timer),
    );

    write_pdo_mapping_eds(
        out,
        map_idx,
        &format!("{prefix}{} Mapping", pdo.number),
        pdo.mapping,
        mappings,
    );
}

fn write_pdo_mapping_eds(
    out: &mut String,
    index: u16,
    name: &str,
    mapping_kind: MappingKind,
    mappings: &[crate::codegen::ResolvedMapping],
) {
    // Immutable mapping (default): the record is a device invariant, so the
    // exact CiA 306 access type is `const` (read-only, value never changes).
    // Mutable = CiA 301 dynamic mapping, rw behind the unlock protocol.
    let access = match mapping_kind {
        MappingKind::Mutable { .. } => "rw",
        MappingKind::Immutable => "const",
    };
    let exported_mapping_slots = match mapping_kind {
        MappingKind::Mutable { max } => max,
        MappingKind::Immutable => mappings.len() as u8,
    };
    write_record_header(out, index, name, exported_mapping_slots + 1);
    writeln!(out, "[{:04X}sub0]", index).unwrap();
    writeln!(out, "ParameterName=Number of Mapped Objects").unwrap();
    writeln!(out, "ObjectType=0x7").unwrap();
    writeln!(out, "DataType=0x0005").unwrap();
    writeln!(out, "AccessType={access}").unwrap();
    writeln!(out, "DefaultValue=0x{:X}", mappings.len()).unwrap();
    writeln!(out, "PDOMapping=0").unwrap();
    // Limits describe the writable value range, so they only carry meaning for a
    // mutable (rw) count. A const count can't be written — no range to advertise.
    if matches!(mapping_kind, MappingKind::Mutable { .. }) {
        write_pdo_sub_limits(out, 0, exported_mapping_slots);
    }
    writeln!(out).unwrap();

    for sub in 1..=exported_mapping_slots {
        let default_value = mappings
            .get((sub - 1) as usize)
            .map(|m| format!("0x{:08X}", m.raw()))
            .unwrap_or_else(|| "0x00000000".to_string());
        write_pdo_sub(
            out,
            index,
            sub,
            &format!("Mapping Entry {sub}"),
            0x0007,
            access,
            &default_value,
        );
    }
}

/// Write the EDS file to the given path (relative to CARGO_MANIFEST_DIR, or
/// absolute). The file is only rewritten when its content changes, so
/// repeated expansions (rust-analyzer, incremental builds) do not touch it.
/// Failure is a compile error: the attribute explicitly asks for the file.
pub fn export_eds_file(eds: &str, path: &str) -> Result<(), String> {
    let path = std::path::Path::new(path);
    let full_path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").map_err(|_| {
            "#[export_eds]: CARGO_MANIFEST_DIR is not set; use an absolute path".to_string()
        })?;
        std::path::Path::new(&manifest_dir).join(path)
    };
    if std::fs::read_to_string(&full_path).is_ok_and(|current| current == eds) {
        return Ok(());
    }
    if let Some(parent) = full_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("#[export_eds]: cannot create {}: {e}", parent.display()))?;
    }
    std::fs::write(&full_path, eds)
        .map_err(|e| format!("#[export_eds]: cannot write {}: {e}", full_path.display()))
}
