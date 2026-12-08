use crate::dsl::*;
use proc_macro2::{Literal, TokenStream};
use quote::{format_ident, quote};

/// Flatten an OdDefinition into a list of (index, subindex, name, VarDef).
pub(crate) struct FlatEntry {
    pub(crate) index: u16,
    pub(crate) subindex: u8,
    pub(crate) field_name: syn::Ident,
    pub(crate) var: VarDef,
}

pub(crate) fn flatten(entries: &[OdEntry]) -> Vec<FlatEntry> {
    let mut flat = Vec::new();
    for entry in entries {
        match &entry.kind {
            EntryKind::Var(var) => {
                flat.push(FlatEntry {
                    index: entry.index,
                    subindex: 0,
                    field_name: entry.name.clone(),
                    var: var.clone(),
                });
            }
            EntryKind::Record(subs) => {
                for sub in subs {
                    flat.push(FlatEntry {
                        index: entry.index,
                        subindex: sub.subindex,
                        field_name: sub.name.clone(),
                        var: sub.var.clone(),
                    });
                }
            }
            EntryKind::Array(_) => {}
        }
    }
    flat
}

/// Collect array definitions from entries.
struct ArrayEntry {
    index: u16,
    field_name: syn::Ident,
    def: ArrayDef,
}

fn collect_arrays(entries: &[OdEntry]) -> Vec<ArrayEntry> {
    entries
        .iter()
        .filter_map(|e| {
            if let EntryKind::Array(def) = &e.kind {
                Some(ArrayEntry {
                    index: e.index,
                    field_name: e.name.clone(),
                    def: def.clone(),
                })
            } else {
                None
            }
        })
        .collect()
}

/// Resolved PDO mapping: field name → (index, subindex, bit_length).
pub(crate) struct ResolvedMapping {
    pub(crate) index: u16,
    pub(crate) subindex: u8,
    pub(crate) bit_length: u8,
}

impl ResolvedMapping {
    /// The CiA 301 PDO mapping entry value: index << 16 | subindex << 8 | bits.
    pub(crate) fn raw(&self) -> u32 {
        (self.index as u32) << 16 | (self.subindex as u32) << 8 | self.bit_length as u32
    }
}

/// Resolve PDO field names to (index, subindex, bit_length) using the full flat entry list
/// (including stack-owned `0x1001` so TPDOs can map the error register by its declared name).
pub(crate) fn resolve_pdo_mappings(
    pdo: &PdoDef,
    flat: &[FlatEntry],
) -> Result<Vec<ResolvedMapping>, String> {
    let pdo_label = format!(
        "{}[{}]",
        match pdo.direction {
            PdoDirection::Tpdo => "tpdo",
            PdoDirection::Rpdo => "rpdo",
        },
        pdo.number,
    );
    let mut resolved = Vec::new();
    for mapping in &pdo.mappings {
        if let Some(raw_mapping) = mapping.raw_mapping {
            resolved.push(ResolvedMapping {
                index: (raw_mapping >> 16) as u16,
                subindex: ((raw_mapping >> 8) & 0xFF) as u8,
                bit_length: raw_mapping as u8,
            });
            continue;
        }
        let field_name = &mapping.field_name;
        let entry = flat
            .iter()
            .find(|e| e.field_name == *field_name)
            .ok_or_else(|| {
                format!(
                    "{pdo_label} references unknown field `{field_name}`. \
                     Make sure it is defined as a VAR or RECORD sub-entry in the OD.",
                )
            })?;
        if !entry.var.pdo_mappable {
            return Err(format!(
                "{pdo_label} maps field `{field_name}` (0x{:04X}:{}) which is not PDO-mappable",
                entry.index, entry.subindex
            ));
        }
        let ty = entry.var.type_name.to_string();
        let size = type_size(&ty).ok_or_else(|| {
            format!("{pdo_label} maps field `{field_name}` with unsupported type `{ty}`")
        })?;
        let default_bits = if ty == "bool" { 1 } else { size as u8 * 8 };
        let bit_length = mapping.bit_length.unwrap_or(default_bits);
        resolved.push(ResolvedMapping {
            index: entry.index,
            subindex: entry.subindex,
            bit_length,
        });
    }
    let total_bits: usize = resolved.iter().map(|m| m.bit_length as usize).sum();
    if total_bits > PDO_MAX_PAYLOAD_BITS {
        return Err(format!(
            "{pdo_label} maps {total_bits} bits, but classic CANopen PDOs can carry at most {PDO_MAX_PAYLOAD_BITS} bits"
        ));
    }
    Ok(resolved)
}

fn access_tokens(access: AccessKind) -> TokenStream {
    let ident = match access {
        AccessKind::Ro => format_ident!("Ro"),
        AccessKind::Rw => format_ident!("Rw"),
        AccessKind::Wo => format_ident!("Wo"),
        AccessKind::Const => format_ident!("Const"),
    };
    quote! { canopen_core::od::AccessType::#ident }
}

fn cob_id_source_tokens(spec: Option<CobIdSpec>, dir: PdoDirection, number: u16) -> TokenStream {
    match spec {
        Some(CobIdSpec::Absolute(id)) => {
            quote! { canopen_core::comm::CobIdSource::Absolute(#id) }
        }
        Some(CobIdSpec::NodeRelative(raw)) => {
            let base = (raw & 0x7FF) as u16;
            let flags = raw & 0xE000_0000;
            quote! { canopen_core::comm::CobIdSource::NodeRelative { base: #base, flags: #flags } }
        }
        None => {
            let base: u16 = match dir {
                PdoDirection::Tpdo => 0x180 + (number - 1) * 0x100,
                PdoDirection::Rpdo => 0x200 + (number - 1) * 0x100,
            };
            quote! { canopen_core::comm::CobIdSource::NodeRelative { base: #base, flags: 0 } }
        }
    }
}

fn sdo_cob_source_tokens(spec: CobIdSpec) -> TokenStream {
    match spec {
        CobIdSpec::Absolute(id) => quote! { canopen_core::comm::CobIdSource::Absolute(#id) },
        CobIdSpec::NodeRelative(raw) => {
            let base = (raw & 0x7FF) as u16;
            let flags = raw & 0xE000_0000;
            quote! { canopen_core::comm::CobIdSource::NodeRelative { base: #base, flags: #flags } }
        }
    }
}

fn transmission_type_tokens(raw: u8) -> TokenStream {
    match raw {
        0 => quote! { canopen_core::pdo::TransmissionType::SyncAcyclic },
        1..=240 => quote! { canopen_core::pdo::TransmissionType::SyncCyclic(#raw) },
        254 => quote! { canopen_core::pdo::TransmissionType::EventDrivenManufacturer },
        255 => quote! { canopen_core::pdo::TransmissionType::EventDriven },
        other => quote! { canopen_core::pdo::TransmissionType::from_raw(#other).unwrap() },
    }
}

fn expr_or_default(expr: &Option<syn::Expr>, default: TokenStream) -> TokenStream {
    match expr {
        Some(e) => quote! { (#e) },
        None => default,
    }
}

fn is_literal_0x80(expr: &syn::Expr) -> bool {
    if let syn::Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Int(li),
        ..
    }) = expr
    {
        return li.base10_parse::<u32>().ok() == Some(0x80);
    }
    false
}

pub fn generate(od: OdDefinition) -> TokenStream {
    let all_flat = flatten(&od.entries);
    let all_mappings = match od
        .pdos
        .iter()
        .map(|pdo| resolve_pdo_mappings(pdo, &all_flat))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(mappings) => mappings,
        Err(error) => return syn::Error::new(od.name.span(), error).to_compile_error(),
    };

    // EDS export consumes the same macro-time OdDefinition model (RFC §6.3).
    let eds_content = crate::eds_export::generate_eds(&od, &all_mappings);
    if let Some(path) = &od.export_eds_path {
        if let Err(message) = crate::eds_export::export_eds_file(&eds_content, path) {
            return syn::Error::new(proc_macro2::Span::call_site(), message).to_compile_error();
        }
    }
    let eds_compressed = miniz_oxide::deflate::compress_to_vec(eds_content.as_bytes(), 6);
    let vis = &od.vis;
    let name = &od.name;
    let use_alloc = od.use_alloc;

    // Partition entries into application entries (stored in OD) and stack entries
    // (initial configuration for COMM_DEFAULTS; not OD fields).
    let app_entries: Vec<OdEntry> = od
        .entries
        .iter()
        .filter(|e| !is_stack_index(e.index))
        .cloned()
        .collect();
    let flat = flatten(&app_entries);
    let arrays = collect_arrays(&app_entries);

    // Count TPDOs and RPDOs
    let tpdo_defs: Vec<&PdoDef> = od
        .pdos
        .iter()
        .filter(|p| p.direction == PdoDirection::Tpdo)
        .collect();
    let rpdo_defs: Vec<&PdoDef> = od
        .pdos
        .iter()
        .filter(|p| p.direction == PdoDirection::Rpdo)
        .collect();
    let tpdo_count = tpdo_defs.len();
    let rpdo_count = rpdo_defs.len();

    for (label, defs) in [("tpdo", &tpdo_defs), ("rpdo", &rpdo_defs)] {
        let mut numbers: Vec<u16> = defs.iter().map(|p| p.number).collect();
        numbers.sort_unstable();
        numbers.dedup();
        if numbers.len() != defs.len() {
            panic!("duplicate {label}[N] definition: each PDO number may only be declared once");
        }
    }

    let mappings_for = |direction| {
        od.pdos
            .iter()
            .zip(&all_mappings)
            .filter_map(|(definition, mappings)| {
                (definition.direction == direction).then_some(mappings)
            })
            .collect::<Vec<_>>()
    };
    let tpdo_resolved = mappings_for(PdoDirection::Tpdo);
    let rpdo_resolved = mappings_for(PdoDirection::Rpdo);

    // ---- Additional SDO servers (0x1201+) ----
    let sdo_servers = &od.sdo_servers;
    let sdo_count = sdo_servers.len();
    {
        let mut nums: Vec<u16> = sdo_servers.iter().map(|s| s.number).collect();
        nums.sort_unstable();
        nums.dedup();
        if nums.len() != sdo_servers.len() {
            panic!(
                "duplicate sdo_server[N] definition: each server number may only be declared once"
            );
        }
    }
    // Compile-time SDO server COB-ID collision check
    {
        let mut slots: Vec<(bool, u32, String)> = vec![
            (
                true,
                0x600,
                "the default SDO server rx (0x600+node_id)".to_string(),
            ),
            (
                true,
                0x580,
                "the default SDO server tx (0x580+node_id)".to_string(),
            ),
        ];
        for s in sdo_servers.iter() {
            for (spec, dir) in [(s.cob_rx, "cob_rx"), (s.cob_tx, "cob_tx")] {
                let (is_rel, val) = match spec {
                    CobIdSpec::Absolute(id) => (false, id),
                    CobIdSpec::NodeRelative(base) => (true, base),
                };
                slots.push((is_rel, val, format!("sdo_server[{}] {dir}", s.number)));
            }
        }
        for i in 0..slots.len() {
            for j in (i + 1)..slots.len() {
                if slots[i].0 == slots[j].0 && slots[i].1 == slots[j].1 {
                    panic!(
                        "SDO server COB-ID collision: {} and {} resolve to the same COB-ID",
                        slots[i].2, slots[j].2
                    );
                }
            }
        }
    }

    // ---- Extract stack object defaults for COMM_DEFAULTS ----
    let find_stack = |idx: u16| od.entries.iter().find(|e| e.index == idx);

    let error_register_default = match find_stack(0x1001) {
        Some(OdEntry {
            kind: EntryKind::Var(v),
            ..
        }) => {
            let pdo_mappable = v.pdo_mappable;
            quote! { Some(canopen_core::comm::ErrorRegisterDefault { pdo_mappable: #pdo_mappable }) }
        }
        _ => quote! { None },
    };

    let sync_cob_id_default = match find_stack(0x1005) {
        Some(OdEntry {
            kind: EntryKind::Var(v),
            ..
        }) => {
            let val = expr_or_default(&v.default_value, quote! { 0x80u32 });
            let acc = access_tokens(v.access);
            quote! { Some((#val as u32, #acc)) }
        }
        _ => quote! { None },
    };

    let sync_period_default = match find_stack(0x1006) {
        Some(OdEntry {
            kind: EntryKind::Var(v),
            ..
        }) => {
            let val = expr_or_default(&v.default_value, quote! { 0u32 });
            let acc = access_tokens(v.access);
            quote! { Some((#val as u32, #acc)) }
        }
        _ => quote! { None },
    };

    let sync_window_default = match find_stack(0x1007) {
        Some(OdEntry {
            kind: EntryKind::Var(v),
            ..
        }) => {
            let val = expr_or_default(&v.default_value, quote! { 0u32 });
            let acc = access_tokens(v.access);
            quote! { Some((#val as u32, #acc)) }
        }
        _ => quote! { None },
    };

    let sync_overflow_default = match find_stack(0x1019) {
        Some(OdEntry {
            kind: EntryKind::Var(v),
            ..
        }) => {
            let val = expr_or_default(&v.default_value, quote! { 0u8 });
            let acc = access_tokens(v.access);
            quote! { Some((#val as u8, #acc)) }
        }
        _ => quote! { None },
    };

    fn extract_node_relative_offset(expr: &syn::Expr) -> Option<&syn::Expr> {
        if let syn::Expr::Binary(bin) = expr {
            if matches!(bin.op, syn::BinOp::Add(_)) {
                let is_node_id = |e: &syn::Expr| {
                    matches!(e, syn::Expr::Path(p) if p.path.is_ident("node_id"))
                };
                if is_node_id(&bin.left) {
                    return Some(&bin.right);
                }
                if is_node_id(&bin.right) {
                    return Some(&bin.left);
                }
            }
        }
        None
    }

    let emcy_cob_id_default = match find_stack(0x1014) {
        Some(OdEntry {
            kind: EntryKind::Var(v),
            ..
        }) => {
            let cob = match &v.default_value {
                None => quote! { canopen_core::comm::CobIdSource::NodeRelative { base: 0x080, flags: 0 } },
                Some(expr) if is_literal_0x80(expr) => {
                    quote! { canopen_core::comm::CobIdSource::NodeRelative { base: 0x080, flags: 0 } }
                }
                Some(expr) => {
                    if let Some(offset) = extract_node_relative_offset(expr) {
                        quote! {
                            canopen_core::comm::CobIdSource::NodeRelative {
                                base: ((#offset as u32) & 0x7FF) as u16,
                                flags: (#offset as u32) & 0xE000_0000,
                            }
                        }
                    } else {
                        quote! { canopen_core::comm::CobIdSource::Absolute(#expr as u32) }
                    }
                }
            };
            let acc = access_tokens(v.access);
            quote! { Some((#cob, #acc)) }
        }
        _ => quote! { None },
    };

    let emcy_inhibit_default = match find_stack(0x1015) {
        Some(OdEntry {
            kind: EntryKind::Var(v),
            ..
        }) => {
            let val = expr_or_default(&v.default_value, quote! { 0u16 });
            let acc = access_tokens(v.access);
            quote! { Some((#val as u16, #acc)) }
        }
        _ => quote! { None },
    };

    let hb_producer_default = match find_stack(0x1017) {
        Some(OdEntry {
            kind: EntryKind::Var(v),
            ..
        }) => {
            let val = expr_or_default(&v.default_value, quote! { 0u16 });
            let acc = access_tokens(v.access);
            quote! { Some((#val as u16, #acc)) }
        }
        _ => quote! { None },
    };

    let (hb_count, hb_consumer_access_default, hb_consumer_slot_access_default, hb_consumer_values): (
        usize,
        TokenStream,
        TokenStream,
        Vec<TokenStream>,
    ) = match find_stack(0x1016) {
        Some(OdEntry {
            kind: EntryKind::Array(a),
            ..
        }) => {
            let acc = access_tokens(a.access);
            let vals = vec![quote! { 0u32 }; a.count];
            (a.count, quote! { Some(#acc) }, quote! { None }, vals)
        }
        Some(OdEntry {
            kind: EntryKind::Record(subs),
            ..
        }) => {
            let max_sub = subs.iter().map(|s| s.subindex).max().unwrap_or(0) as usize;
            let mut vals = vec![quote! { 0u32 }; max_sub];
            let mut slot_accs = vec![quote! { None }; max_sub];
            for sub in subs {
                if sub.subindex >= 1 {
                    let idx = (sub.subindex - 1) as usize;
                    vals[idx] = expr_or_default(&sub.var.default_value, quote! { 0u32 });
                    let acc = access_tokens(sub.var.access);
                    slot_accs[idx] = quote! { Some(#acc) };
                }
            }
            (
                max_sub,
                quote! { None },
                quote! { Some(&[#(#slot_accs),*]) },
                vals,
            )
        }
        _ => (0, quote! { None }, quote! { None }, Vec::new()),
    };

    let has_default_sdo = find_stack(0x1200).is_some();

    let identity_default = match find_stack(0x1018) {
        Some(OdEntry {
            kind: EntryKind::Record(subs),
            ..
        }) => {
            let max_sub = subs.iter().map(|s| s.subindex).max().unwrap_or(0);
            let mut present_mask: u8 = 0;
            for s in subs {
                if (1..=4).contains(&s.subindex) {
                    present_mask |= 1u8 << (s.subindex - 1);
                }
            }
            let sub_val = |n: u8| {
                subs.iter()
                    .find(|s| s.subindex == n)
                    .map(|s| expr_or_default(&s.var.default_value, quote! { 0u32 }))
                    .unwrap_or_else(|| quote! { 0u32 })
            };
            let vendor = sub_val(1);
            let product = sub_val(2);
            let revision = sub_val(3);
            let serial = sub_val(4);
            quote! {
                Some(canopen_core::comm::IdentityDefault {
                    max_sub: #max_sub,
                    present_mask: #present_mask,
                    identity: canopen_core::lss::LssIdentity {
                        vendor_id: #vendor as u32,
                        product_code: #product as u32,
                        revision: #revision as u32,
                        serial: #serial as u32,
                    },
                })
            }
        }
        _ => quote! { None },
    };

    // ---- Build PdoDefault arrays for COMM_DEFAULTS ----
    let make_pdo_default_tokens =
        |pdo: &PdoDef, mappings: &[ResolvedMapping]| -> TokenStream {
            let num = pdo.number;
            let cob = cob_id_source_tokens(pdo.cob_id, pdo.direction, pdo.number);
            let tt = transmission_type_tokens(pdo.transmission_type);
            let inh = pdo.inhibit_time;
            let timer = pdo.event_timer;
            let map_items: Vec<TokenStream> = mappings
                .iter()
                .map(|m| {
                    let idx = m.index;
                    let sub = m.subindex;
                    let bits = m.bit_length;
                    quote! {
                        canopen_core::pdo::PdoMapping {
                            index: #idx,
                            subindex: #sub,
                            bit_length: #bits,
                        }
                    }
                })
                .collect();
            let kind = match pdo.mapping {
                MappingKind::Immutable => {
                    quote! { canopen_core::comm::MappingKindDefault::Immutable }
                }
                MappingKind::Mutable { max } => {
                    quote! { canopen_core::comm::MappingKindDefault::Mutable { max: #max } }
                }
            };
            quote! {
                canopen_core::comm::PdoDefault {
                    number: canopen_core::pdo::PdoNumber::of::<#num>(),
                    comm: canopen_core::comm::PdoComm {
                        cob: #cob,
                        transmission_type: #tt,
                        inhibit_100us: #inh,
                        timer_ms: #timer,
                        sync_start: 0,
                    },
                    mapping: &[#(#map_items),*],
                    kind: #kind,
                }
            }
        };

    let tpdo_default_items: Vec<TokenStream> = tpdo_defs
        .iter()
        .zip(&tpdo_resolved)
        .map(|(p, m)| make_pdo_default_tokens(p, m))
        .collect();
    let rpdo_default_items: Vec<TokenStream> = rpdo_defs
        .iter()
        .zip(&rpdo_resolved)
        .map(|(p, m)| make_pdo_default_tokens(p, m))
        .collect();

    let sdo_default_items: Vec<TokenStream> = sdo_servers
        .iter()
        .map(|s| {
            let number = s.number;
            let rx = sdo_cob_source_tokens(s.cob_rx);
            let tx = sdo_cob_source_tokens(s.cob_tx);
            quote! {
                canopen_core::comm::SdoServerParams {
                    number: #number,
                    cob_rx: #rx,
                    cob_tx: #tx,
                }
            }
        })
        .collect();

    let comm_defaults_name = format_ident!("{}_COMM_DEFAULTS", to_screaming_snake(&name.to_string()));
    let comm_defaults_const = quote! {
        const #comm_defaults_name: canopen_core::comm::CommDefaults = canopen_core::comm::CommDefaults {
            error_register: #error_register_default,
            sync_cob_id: #sync_cob_id_default,
            sync_period_us: #sync_period_default,
            sync_window_us: #sync_window_default,
            sync_counter_overflow: #sync_overflow_default,
            emcy_cob_id: #emcy_cob_id_default,
            emcy_inhibit_100us: #emcy_inhibit_default,
            hb_producer: #hb_producer_default,
            hb_consumer_access: #hb_consumer_access_default,
            hb_consumer_slot_access: #hb_consumer_slot_access_default,
            identity: #identity_default,
            has_store_eds: true,
            has_default_sdo: #has_default_sdo,
            tpdos: &[#(#tpdo_default_items),*],
            rpdos: &[#(#rpdo_default_items),*],
            hb_consumers: &[#(#hb_consumer_values as u32),*],
            sdo_servers: &[#(#sdo_default_items),*],
        };
    };

    // ---- Generate per-device CommStorage struct (#name + "Comm") ----
    let comm_name = format_ident!("{}Comm", name);
    let mut comm_struct_fields: Vec<TokenStream> = vec![
        quote! { tpdo_comm: [canopen_core::comm::PdoComm; #tpdo_count] },
        quote! { rpdo_comm: [canopen_core::comm::PdoComm; #rpdo_count] },
        quote! { hb_consumers: [u32; #hb_count] },
    ];
    let mut comm_default_inits: Vec<TokenStream> = vec![
        quote! { tpdo_comm: [canopen_core::comm::PdoComm::DISABLED; #tpdo_count] },
        quote! { rpdo_comm: [canopen_core::comm::PdoComm::DISABLED; #rpdo_count] },
        quote! { hb_consumers: [0u32; #hb_count] },
    ];
    let mut comm_restore_stmts: Vec<TokenStream> = Vec::new();
    let mut tpdo_mapping_arms: Vec<TokenStream> = Vec::new();
    let mut tpdo_mapping_mut_arms: Vec<TokenStream> = Vec::new();
    let mut rpdo_mapping_arms: Vec<TokenStream> = Vec::new();
    let mut rpdo_mapping_mut_arms: Vec<TokenStream> = Vec::new();

    for (i, pdo) in tpdo_defs.iter().enumerate() {
        comm_restore_stmts.push(quote! {
            self.tpdo_comm[#i] = #comm_defaults_name.tpdos[#i].comm;
        });
        match pdo.mapping {
            MappingKind::Immutable => {
                tpdo_mapping_arms.push(quote! {
                    #i => {
                        let m = #comm_defaults_name.tpdos[#i].mapping;
                        canopen_core::comm::MappingView {
                            entries: m,
                            active: m.len() as u8,
                            mutable: false,
                        }
                    }
                });
            }
            MappingKind::Mutable { max } => {
                let max_usize = max as usize;
                let map_field = format_ident!("tpdo_map_{i}");
                let act_field = format_ident!("tpdo_active_{i}");
                comm_struct_fields.push(quote! { #map_field: [canopen_core::pdo::PdoMapping; #max_usize] });
                comm_struct_fields.push(quote! { #act_field: u8 });
                comm_default_inits.push(quote! { #map_field: [canopen_core::pdo::PdoMapping { index: 0, subindex: 0, bit_length: 0 }; #max_usize] });
                comm_default_inits.push(quote! { #act_field: 0 });
                comm_restore_stmts.push(quote! {
                    {
                        let src = #comm_defaults_name.tpdos[#i].mapping;
                        self.#map_field = [canopen_core::pdo::PdoMapping { index: 0, subindex: 0, bit_length: 0 }; #max_usize];
                        self.#map_field[..src.len()].copy_from_slice(src);
                        self.#act_field = src.len() as u8;
                    }
                });
                tpdo_mapping_arms.push(quote! {
                    #i => canopen_core::comm::MappingView {
                        entries: &self.#map_field,
                        active: self.#act_field,
                        mutable: true,
                    }
                });
                tpdo_mapping_mut_arms.push(quote! {
                    #i => Some((&mut self.#map_field[..], &mut self.#act_field))
                });
            }
        }
    }

    for (i, pdo) in rpdo_defs.iter().enumerate() {
        comm_restore_stmts.push(quote! {
            self.rpdo_comm[#i] = #comm_defaults_name.rpdos[#i].comm;
        });
        match pdo.mapping {
            MappingKind::Immutable => {
                rpdo_mapping_arms.push(quote! {
                    #i => {
                        let m = #comm_defaults_name.rpdos[#i].mapping;
                        canopen_core::comm::MappingView {
                            entries: m,
                            active: m.len() as u8,
                            mutable: false,
                        }
                    }
                });
            }
            MappingKind::Mutable { max } => {
                let max_usize = max as usize;
                let map_field = format_ident!("rpdo_map_{i}");
                let act_field = format_ident!("rpdo_active_{i}");
                comm_struct_fields.push(quote! { #map_field: [canopen_core::pdo::PdoMapping; #max_usize] });
                comm_struct_fields.push(quote! { #act_field: u8 });
                comm_default_inits.push(quote! { #map_field: [canopen_core::pdo::PdoMapping { index: 0, subindex: 0, bit_length: 0 }; #max_usize] });
                comm_default_inits.push(quote! { #act_field: 0 });
                comm_restore_stmts.push(quote! {
                    {
                        let src = #comm_defaults_name.rpdos[#i].mapping;
                        self.#map_field = [canopen_core::pdo::PdoMapping { index: 0, subindex: 0, bit_length: 0 }; #max_usize];
                        self.#map_field[..src.len()].copy_from_slice(src);
                        self.#act_field = src.len() as u8;
                    }
                });
                rpdo_mapping_arms.push(quote! {
                    #i => canopen_core::comm::MappingView {
                        entries: &self.#map_field,
                        active: self.#act_field,
                        mutable: true,
                    }
                });
                rpdo_mapping_mut_arms.push(quote! {
                    #i => Some((&mut self.#map_field[..], &mut self.#act_field))
                });
            }
        }
    }

    if hb_count > 0 {
        comm_restore_stmts.push(quote! {
            self.hb_consumers.copy_from_slice(#comm_defaults_name.hb_consumers);
        });
    }

    let comm_struct_def = quote! {
        #vis struct #comm_name {
            #(#comm_struct_fields,)*
        }

        impl canopen_core::comm::CommStorage for #comm_name {
            const TPDO: usize = #tpdo_count;
            const RPDO: usize = #rpdo_count;
            const SDO: usize = #sdo_count;
            const HB: usize = #hb_count;

            fn defaults(_d: &'static canopen_core::comm::CommDefaults) -> Self {
                let mut s = Self {
                    #(#comm_default_inits,)*
                };
                s.restore_defaults(_d);
                s
            }

            fn restore_defaults(&mut self, _d: &'static canopen_core::comm::CommDefaults) {
                #(#comm_restore_stmts)*
            }

            fn pdo_number(&self, dir: canopen_core::comm::PdoDir, slot: usize) -> Option<canopen_core::pdo::PdoNumber> {
                match dir {
                    canopen_core::comm::PdoDir::Tx => #comm_defaults_name.tpdos.get(slot).map(|p| p.number),
                    canopen_core::comm::PdoDir::Rx => #comm_defaults_name.rpdos.get(slot).map(|p| p.number),
                }
            }

            fn pdo(&self, dir: canopen_core::comm::PdoDir, slot: usize) -> &canopen_core::comm::PdoComm {
                match dir {
                    canopen_core::comm::PdoDir::Tx => &self.tpdo_comm[slot],
                    canopen_core::comm::PdoDir::Rx => &self.rpdo_comm[slot],
                }
            }

            fn pdo_mut(&mut self, dir: canopen_core::comm::PdoDir, slot: usize) -> &mut canopen_core::comm::PdoComm {
                match dir {
                    canopen_core::comm::PdoDir::Tx => &mut self.tpdo_comm[slot],
                    canopen_core::comm::PdoDir::Rx => &mut self.rpdo_comm[slot],
                }
            }

            fn mapping(&self, dir: canopen_core::comm::PdoDir, slot: usize) -> canopen_core::comm::MappingView<'_> {
                match dir {
                    canopen_core::comm::PdoDir::Tx => match slot {
                        #(#tpdo_mapping_arms,)*
                        _ => canopen_core::comm::MappingView { entries: &[], active: 0, mutable: false },
                    },
                    canopen_core::comm::PdoDir::Rx => match slot {
                        #(#rpdo_mapping_arms,)*
                        _ => canopen_core::comm::MappingView { entries: &[], active: 0, mutable: false },
                    },
                }
            }

            #[inline]
            fn mapping_mut(&mut self, dir: canopen_core::comm::PdoDir, slot: usize) -> Option<(&mut [canopen_core::pdo::PdoMapping], &mut u8)> {
                match dir {
                    canopen_core::comm::PdoDir::Tx => match slot {
                        #(#tpdo_mapping_mut_arms,)*
                        _ => None,
                    },
                    canopen_core::comm::PdoDir::Rx => match slot {
                        #(#rpdo_mapping_mut_arms,)*
                        _ => None,
                    },
                }
            }

            fn hb_consumers(&self) -> &[u32] {
                &self.hb_consumers
            }

            fn hb_consumers_mut(&mut self) -> &mut [u32] {
                &mut self.hb_consumers
            }

            fn sdo_servers(&self) -> &[canopen_core::comm::SdoServerParams] {
                #comm_defaults_name.sdo_servers
            }
        }
    };

    // ---- Generate application struct fields & defaults (skip external objects) ----
    let struct_fields: Vec<TokenStream> = flat
        .iter()
        .filter(|e| !e.var.external)
        .map(|e| {
            let fname = &e.field_name;
            let ty_str = e.var.type_name.to_string();
            if is_variable_length_type(&ty_str) {
                if use_alloc {
                    if ty_str == "visible_string" {
                        quote! { pub #fname: alloc::string::String }
                    } else {
                        quote! { pub #fname: alloc::vec::Vec<u8> }
                    }
                } else {
                    let cap = e.var.capacity.unwrap_or_else(|| {
                        panic!("Variable-length type `{ty_str}` for field `{fname}` requires a capacity (e.g. {ty_str}<64>). Use #[use_alloc] for dynamic allocation.")
                    });
                    let cap_lit = Literal::usize_unsuffixed(cap);
                    if ty_str == "visible_string" {
                        quote! { pub #fname: canopen_core::heapless::String<#cap_lit> }
                    } else {
                        quote! { pub #fname: canopen_core::heapless::Vec<u8, #cap_lit> }
                    }
                }
            } else {
                let ty = rust_repr_type(&e.var.type_name);
                quote! { pub #fname: #ty }
            }
        })
        .collect();

    let field_defaults: Vec<TokenStream> = flat
        .iter()
        .filter(|e| !e.var.external)
        .map(|e| {
            let fname = &e.field_name;
            let ty_str = e.var.type_name.to_string();
            if is_variable_length_type(&ty_str) {
                if use_alloc {
                    if ty_str == "visible_string" {
                        if let Some(ref default_expr) = e.var.default_value {
                            quote! { #fname: alloc::string::String::from(#default_expr) }
                        } else {
                            quote! { #fname: alloc::string::String::new() }
                        }
                    } else {
                        quote! { #fname: alloc::vec::Vec::new() }
                    }
                } else if ty_str == "visible_string" {
                    if let Some(ref default_expr) = e.var.default_value {
                        quote! { #fname: {
                            let mut s = canopen_core::heapless::String::new();
                            let _ = s.push_str(#default_expr);
                            s
                        }}
                    } else {
                        quote! { #fname: canopen_core::heapless::String::new() }
                    }
                } else {
                    quote! { #fname: canopen_core::heapless::Vec::new() }
                }
            } else if let Some(ref default_expr) = e.var.default_value {
                quote! { #fname: #default_expr }
            } else {
                let ty = rust_repr_type(&e.var.type_name);
                if ty_str == "bool" {
                    quote! { #fname: false }
                } else if ty_str == "f32" {
                    quote! { #fname: 0.0f32 }
                } else if ty_str == "f64" {
                    quote! { #fname: 0.0f64 }
                } else {
                    quote! { #fname: 0 as #ty }
                }
            }
        })
        .collect();

    // ---- Generate application array fields and defaults ----
    let array_struct_fields: Vec<TokenStream> = arrays
        .iter()
        .map(|a| {
            let fname = &a.field_name;
            let ty = rust_repr_type(&a.def.element_type);
            let count = a.def.count;
            quote! { pub #fname: [#ty; #count] }
        })
        .collect();

    let array_field_defaults: Vec<TokenStream> = arrays
        .iter()
        .map(|a| {
            let fname = &a.field_name;
            let ty_str = a.def.element_type.to_string();
            let ty = rust_repr_type(&a.def.element_type);
            let count = a.def.count;
            if ty_str == "bool" {
                quote! { #fname: [false; #count] }
            } else if ty_str == "f32" {
                quote! { #fname: [0.0f32; #count] }
            } else if ty_str == "f64" {
                quote! { #fname: [0.0f64; #count] }
            } else {
                quote! { #fname: [0 as #ty; #count] }
            }
        })
        .collect();

    // ---- Generate metadata + read/write/write_local arms for application entries ----
    let mut array_read_arms: Vec<TokenStream> = Vec::new();
    let mut array_write_arms: Vec<TokenStream> = Vec::new();
    let mut array_write_local_arms: Vec<TokenStream> = Vec::new();
    let mut array_meta_entries: Vec<TokenStream> = Vec::new();

    for entry in &app_entries {
        if let EntryKind::Record(subs) = &entry.kind {
            let index = entry.index;
            let max_sub = subs.iter().map(|s| s.subindex).max().unwrap_or(0);
            array_meta_entries.push(quote! {
                canopen_core::od::OdEntryMeta {
                    index: #index, subindex: 0,
                    data_type: canopen_core::datatypes::DataType::U8,
                    access: canopen_core::od::AccessType::Ro,
                    pdo_mappable: false,
                    name: "highest_sub_index_supported",
                    max_size: None,
                }
            });
            array_read_arms.push(quote! {
                (#index, 0) => { buf[0] = #max_sub; Ok(1) }
            });
            array_write_arms.push(quote! {
                (#index, 0) => Err(canopen_core::od::OdError::ReadOnly),
            });
            array_write_local_arms.push(quote! {
                (#index, 0) => Err(canopen_core::od::OdError::ReadOnly),
            });
        }
    }

    for a in &arrays {
        let index = a.index;
        let fname = &a.field_name;
        let ty_str = a.def.element_type.to_string();
        let ty = rust_repr_type(&a.def.element_type);
        let count = a.def.count as u8;

        let access_ident = match a.def.access {
            AccessKind::Ro => format_ident!("Ro"),
            AccessKind::Rw => format_ident!("Rw"),
            AccessKind::Wo => format_ident!("Wo"),
            AccessKind::Const => format_ident!("Const"),
        };
        let pdo = a.def.pdo_mappable;
        let dt = type_to_datatype(&ty_str).expect("unsupported array element type");
        let dt_ident = format_ident!("{}", dt);
        let entry_name = fname.to_string();

        array_meta_entries.push(quote! {
            canopen_core::od::OdEntryMeta {
                index: #index, subindex: 0,
                data_type: canopen_core::datatypes::DataType::U8,
                access: canopen_core::od::AccessType::Ro,
                pdo_mappable: false,
                name: "number_of_entries",
                max_size: None,
            }
        });
        array_read_arms.push(quote! {
            (#index, 0) => { buf[0] = #count; Ok(1) }
        });
        array_write_arms.push(quote! {
            (#index, 0) => Err(canopen_core::od::OdError::ReadOnly),
        });
        array_write_local_arms.push(quote! {
            (#index, 0) => Err(canopen_core::od::OdError::ReadOnly),
        });

        for sub in 1..=count {
            array_meta_entries.push(quote! {
                canopen_core::od::OdEntryMeta {
                    index: #index, subindex: #sub,
                    data_type: canopen_core::datatypes::DataType::#dt_ident,
                    access: canopen_core::od::AccessType::#access_ident,
                    pdo_mappable: #pdo,
                    name: #entry_name,
                    max_size: None,
                }
            });
        }

        let size = type_size(&ty_str).expect("unsupported array element type");

        if matches!(a.def.access, AccessKind::Wo) {
            array_read_arms.push(quote! {
                (#index, 1..=#count) => Err(canopen_core::od::OdError::WriteOnly),
            });
        } else if size == 1 {
            if ty_str == "bool" {
                array_read_arms.push(quote! {
                    (#index, sub @ 1..=#count) => {
                        buf[0] = if self.#fname[(sub as usize) - 1] { 1 } else { 0 };
                        Ok(1)
                    }
                });
            } else {
                array_read_arms.push(quote! {
                    (#index, sub @ 1..=#count) => {
                        buf[0] = self.#fname[(sub as usize) - 1] as u8;
                        Ok(1)
                    }
                });
            }
        } else {
            array_read_arms.push(quote! {
                (#index, sub @ 1..=#count) => {
                    let bytes = self.#fname[(sub as usize) - 1].to_le_bytes();
                    buf[..#size].copy_from_slice(&bytes[..#size]);
                    Ok(#size)
                }
            });
        }

        let write_body = if ty_str == "bool" {
            quote! {
                (#index, sub @ 1..=#count) => {
                    if data.len() != 1 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                    self.#fname[(sub as usize) - 1] = data[0] != 0;
                    Ok(())
                }
            }
        } else if size == 1 {
            quote! {
                (#index, sub @ 1..=#count) => {
                    if data.len() != 1 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                    self.#fname[(sub as usize) - 1] = data[0] as #ty;
                    Ok(())
                }
            }
        } else if size == 3 {
            let ext = if ty_str == "i24" {
                quote! { if (data[2] & 0x80) != 0 { 0xFF } else { 0x00 } }
            } else {
                quote! { 0x00 }
            };
            quote! {
                (#index, sub @ 1..=#count) => {
                    if data.len() != 3 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                    let ext: u8 = #ext;
                    self.#fname[(sub as usize) - 1] = <#ty>::from_le_bytes([data[0], data[1], data[2], ext]);
                    Ok(())
                }
            }
        } else {
            quote! {
                (#index, sub @ 1..=#count) => {
                    if data.len() != #size { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                    let mut arr = [0u8; #size];
                    arr.copy_from_slice(&data[..#size]);
                    self.#fname[(sub as usize) - 1] = #ty::from_le_bytes(arr);
                    Ok(())
                }
            }
        };

        array_write_local_arms.push(write_body.clone());
        if matches!(a.def.access, AccessKind::Ro | AccessKind::Const) {
            array_write_arms.push(quote! {
                (#index, 1..=#count) => Err(canopen_core::od::OdError::ReadOnly),
            });
        } else {
            array_write_arms.push(write_body);
        }
    }

    let meta_name = format_ident!("{}_META", to_screaming_snake(&name.to_string()));
    let mut all_meta_entries: Vec<TokenStream> = flat
        .iter()
        .map(|e| {
            let index = e.index;
            let subindex = e.subindex;
            let dt = type_to_datatype(&e.var.type_name.to_string()).expect("unsupported type");
            let dt_ident = format_ident!("{}", dt);
            let access_ident = match e.var.access {
                AccessKind::Ro => format_ident!("Ro"),
                AccessKind::Rw => format_ident!("Rw"),
                AccessKind::Wo => format_ident!("Wo"),
                AccessKind::Const => format_ident!("Const"),
            };
            let pdo = e.var.pdo_mappable;
            let entry_name = e.field_name.to_string();
            let max_size = if let Some(cap) = e.var.capacity {
                let cap = cap as u16;
                quote! { Some(#cap) }
            } else {
                quote! { None }
            };
            quote! {
                canopen_core::od::OdEntryMeta {
                    index: #index,
                    subindex: #subindex,
                    data_type: canopen_core::datatypes::DataType::#dt_ident,
                    access: canopen_core::od::AccessType::#access_ident,
                    pdo_mappable: #pdo,
                    name: #entry_name,
                    max_size: #max_size,
                }
            }
        })
        .collect();
    all_meta_entries.extend(array_meta_entries);

    let read_arms: Vec<TokenStream> = flat
        .iter()
        .map(|e| {
            let index = e.index;
            let subindex = e.subindex;
            let fname = &e.field_name;
            let ty_str = e.var.type_name.to_string();

            if e.var.external {
                return quote! {
                    (#index, #subindex) => Err(canopen_core::od::OdError::Abort(
                        canopen_core::sdo::SdoAbort::UNSUPPORTED_ACCESS,
                    )),
                };
            }

            if matches!(e.var.access, AccessKind::Wo) {
                return quote! {
                    (#index, #subindex) => Err(canopen_core::od::OdError::WriteOnly),
                };
            }

            if is_variable_length_type(&ty_str) {
                if ty_str == "visible_string" {
                    return quote! {
                        (#index, #subindex) => {
                            let data = self.#fname.as_bytes();
                            let len = data.len();
                            if buf.len() < len { return Err(canopen_core::od::OdError::ValueTooLong); }
                            buf[..len].copy_from_slice(data);
                            Ok(len)
                        }
                    };
                } else {
                    return quote! {
                        (#index, #subindex) => {
                            let data = self.#fname.as_slice();
                            let len = data.len();
                            if buf.len() < len { return Err(canopen_core::od::OdError::ValueTooLong); }
                            buf[..len].copy_from_slice(data);
                            Ok(len)
                        }
                    };
                }
            }

            let size = type_size(&ty_str).expect("unsupported type");
            if size == 1 {
                if ty_str == "bool" {
                    quote! {
                        (#index, #subindex) => {
                            buf[0] = if self.#fname { 1 } else { 0 };
                            Ok(1)
                        }
                    }
                } else {
                    quote! {
                        (#index, #subindex) => {
                            buf[0] = self.#fname as u8;
                            Ok(1)
                        }
                    }
                }
            } else {
                quote! {
                    (#index, #subindex) => {
                        let bytes = self.#fname.to_le_bytes();
                        buf[..#size].copy_from_slice(&bytes[..#size]);
                        Ok(#size)
                    }
                }
            }
        })
        .collect();

    let has_external_objects = flat.iter().any(|e| e.var.external);
    let has_snapshot_uploads = flat
        .iter()
        .any(|e| matches!(e.var.upload_policy, crate::dsl::UploadPolicySpec::Snapshot));

    let is_external_arms: Vec<TokenStream> = flat
        .iter()
        .filter(|e| e.var.external)
        .map(|e| {
            let index = e.index;
            let subindex = e.subindex;
            quote! { (#index, #subindex) => true, }
        })
        .collect();

    let upload_policy_arms: Vec<TokenStream> = flat
        .iter()
        .filter_map(|e| {
            let index = e.index;
            let subindex = e.subindex;
            let policy = match e.var.upload_policy {
                crate::dsl::UploadPolicySpec::Default => return None,
                crate::dsl::UploadPolicySpec::Const => quote! { canopen_core::od::UploadPolicy::Const },
                crate::dsl::UploadPolicySpec::Versioned => quote! { canopen_core::od::UploadPolicy::Versioned },
                crate::dsl::UploadPolicySpec::Snapshot => quote! { canopen_core::od::UploadPolicy::Snapshot },
            };
            Some(quote! { (#index, #subindex) => #policy, })
        })
        .collect();

    let read_chunk_varlen_arms: Vec<TokenStream> = flat
        .iter()
        .filter(|e| !e.var.external && !matches!(e.var.access, AccessKind::Wo))
        .filter_map(|e| {
            let ty_str = e.var.type_name.to_string();
            if !is_variable_length_type(&ty_str) {
                return None;
            }
            let index = e.index;
            let subindex = e.subindex;
            let fname = &e.field_name;
            let slice_expr = if ty_str == "visible_string" {
                quote! { self.#fname.as_bytes() }
            } else {
                quote! { self.#fname.as_slice() }
            };
            Some(quote! {
                (#index, #subindex) => {
                    let data = #slice_expr;
                    let total = data.len();
                    let off = (offset as usize).min(total);
                    let n = (total - off).min(buf.len());
                    buf[..n].copy_from_slice(&data[off..off + n]);
                    Ok(canopen_core::od::Chunk {
                        len: n,
                        total: Some(total as u32),
                        version: 0,
                    })
                }
            })
        })
        .collect();

    let read_chunk_impl = if read_chunk_varlen_arms.is_empty() {
        quote! {}
    } else {
        quote! {
            fn read_chunk(
                &self,
                index: u16,
                subindex: u8,
                offset: u32,
                buf: &mut [u8],
            ) -> Result<canopen_core::od::Chunk, canopen_core::od::OdError> {
                match (index, subindex) {
                    #(#read_chunk_varlen_arms)*
                    _ => {
                        let mut tmp = [0u8; 8];
                        let total = self.read(index, subindex, &mut tmp)?;
                        let off = (offset as usize).min(total);
                        let n = (total - off).min(buf.len());
                        buf[..n].copy_from_slice(&tmp[off..off + n]);
                        Ok(canopen_core::od::Chunk {
                            len: n,
                            total: Some(total as u32),
                            version: 0,
                        })
                    }
                }
            }
        }
    };

    let mut write_arms: Vec<TokenStream> = Vec::new();
    let mut write_local_arms: Vec<TokenStream> = Vec::new();
    for e in &flat {
        let index = e.index;
        let subindex = e.subindex;
        let fname = &e.field_name;
        if e.var.external {
            write_arms.push(quote! {
                (#index, #subindex) => Err(canopen_core::od::OdError::Abort(
                    canopen_core::sdo::SdoAbort::UNSUPPORTED_ACCESS,
                )),
            });
            write_local_arms.push(quote! {
                (#index, #subindex) => Err(canopen_core::od::OdError::Abort(
                    canopen_core::sdo::SdoAbort::UNSUPPORTED_ACCESS,
                )),
            });
            continue;
        }
        let ty = rust_repr_type(&e.var.type_name);
        let ty_str = e.var.type_name.to_string();

        let body = if is_variable_length_type(&ty_str) {
            if use_alloc {
                if ty_str == "visible_string" {
                    quote! {
                        (#index, #subindex) => {
                            let s = core::str::from_utf8(data)
                                .map_err(|_| canopen_core::od::OdError::DataTypeMismatch)?;
                            self.#fname.clear();
                            self.#fname.push_str(s);
                            Ok(())
                        }
                    }
                } else {
                    quote! {
                        (#index, #subindex) => {
                            self.#fname.clear();
                            self.#fname.extend_from_slice(data);
                            Ok(())
                        }
                    }
                }
            } else if ty_str == "visible_string" {
                quote! {
                    (#index, #subindex) => {
                        let s = core::str::from_utf8(data)
                            .map_err(|_| canopen_core::od::OdError::DataTypeMismatch)?;
                        if s.len() > self.#fname.capacity() {
                            return Err(canopen_core::od::OdError::ValueTooLong);
                        }
                        self.#fname.clear();
                        self.#fname.push_str(s)
                            .map_err(|_| canopen_core::od::OdError::ValueTooLong)?;
                        Ok(())
                    }
                }
            } else {
                quote! {
                    (#index, #subindex) => {
                        if data.len() > self.#fname.capacity() {
                            return Err(canopen_core::od::OdError::ValueTooLong);
                        }
                        self.#fname.clear();
                        self.#fname.extend_from_slice(data)
                            .map_err(|_| canopen_core::od::OdError::ValueTooLong)?;
                        Ok(())
                    }
                }
            }
        } else {
            let size = type_size(&ty_str).expect("unsupported type");
            if ty_str == "bool" {
                quote! {
                    (#index, #subindex) => {
                        if data.len() != 1 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                        self.#fname = data[0] != 0;
                        Ok(())
                    }
                }
            } else if size == 1 {
                quote! {
                    (#index, #subindex) => {
                        if data.len() != 1 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                        self.#fname = data[0] as #ty;
                        Ok(())
                    }
                }
            } else if size == 3 {
                let ext = if ty_str == "i24" {
                    quote! { if (data[2] & 0x80) != 0 { 0xFF } else { 0x00 } }
                } else {
                    quote! { 0x00 }
                };
                quote! {
                    (#index, #subindex) => {
                        if data.len() != 3 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                        let ext: u8 = #ext;
                        self.#fname = <#ty>::from_le_bytes([data[0], data[1], data[2], ext]);
                        Ok(())
                    }
                }
            } else {
                quote! {
                    (#index, #subindex) => {
                        if data.len() != #size { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                        let mut arr = [0u8; #size];
                        arr.copy_from_slice(&data[..#size]);
                        self.#fname = #ty::from_le_bytes(arr);
                        Ok(())
                    }
                }
            }
        };

        write_local_arms.push(body.clone());
        if matches!(e.var.access, AccessKind::Ro | AccessKind::Const) {
            write_arms.push(quote! {
                (#index, #subindex) => Err(canopen_core::od::OdError::ReadOnly),
            });
        } else {
            write_arms.push(body);
        }
    }

    // ---- Generate sub_count for application entries ----
    let mut sub_counts: std::collections::HashMap<u16, u8> = std::collections::HashMap::new();
    for e in &flat {
        let counter = sub_counts.entry(e.index).or_insert(0);
        if e.subindex > *counter {
            *counter = e.subindex;
        }
    }
    for a in &arrays {
        sub_counts.insert(a.index, a.def.count as u8);
    }
    let sub_count_arms: Vec<TokenStream> = sub_counts
        .iter()
        .map(|(index, max_sub)| {
            quote! { #index => Some(#max_sub), }
        })
        .collect();

    let validate_write_impl = if let Some(ref fn_name) = od.validate_write_fn {
        quote! {
            fn validate_write(&self, index: u16, subindex: u8, data: &[u8]) -> Result<(), canopen_core::od::OdError> {
                self.#fn_name(index, subindex, data)
            }
        }
    } else {
        quote! {}
    };

    // ---- Generate OD address constants (for both app and stack entries) ----
    let mut addr_consts: Vec<TokenStream> = Vec::new();
    for e in &all_flat {
        let const_name = format_ident!("{}", to_screaming_snake(&e.field_name.to_string()));
        let index = e.index;
        let sub = e.subindex;
        let doc = format!("OD address of `{}` (0x{:04X}:{}).", e.field_name, index, sub);
        addr_consts.push(quote! {
            #[doc = #doc]
            pub const #const_name: (u16, u8) = (#index, #sub);
        });
    }
    for a in collect_arrays(&od.entries) {
        let const_name = format_ident!("{}_INDEX", to_screaming_snake(&a.field_name.to_string()));
        let index = a.index;
        let count = a.def.count;
        let doc = format!(
            "OD index of array `{}` (0x{:04X}, subindices 1..={}).",
            a.field_name, index, count
        );
        addr_consts.push(quote! {
            #[doc = #doc]
            pub const #const_name: u16 = #index;
        });
    }

    // ---- Generate typed change enum + OdChanges impl (writable application entries only) ----
    let change_name = format_ident!("{}Change", name);
    let mut change_variants: Vec<TokenStream> = Vec::new();
    let mut decode_arms: Vec<TokenStream> = Vec::new();
    for e in &flat {
        if e.var.external || !matches!(e.var.access, AccessKind::Rw | AccessKind::Wo) {
            continue;
        }
        let variant = format_ident!("{}", to_camel_case(&e.field_name.to_string()));
        let fname = &e.field_name;
        let index = e.index;
        let sub = e.subindex;
        let ty_str = e.var.type_name.to_string();
        if is_variable_length_type(&ty_str) {
            let doc = format!("`{}` (0x{:04X}:{}) was written.", fname, index, sub);
            change_variants.push(quote! { #[doc = #doc] #variant });
            decode_arms.push(quote! {
                (#index, #sub) => Some(#change_name::#variant),
            });
        } else {
            let ty = rust_repr_type(&e.var.type_name);
            let doc = format!(
                "`{}` (0x{:04X}:{}) was written; carries the current value.",
                fname, index, sub
            );
            change_variants.push(quote! { #[doc = #doc] #variant(#ty) });
            decode_arms.push(quote! {
                (#index, #sub) => Some(#change_name::#variant(self.#fname)),
            });
        }
    }
    for a in &arrays {
        if !matches!(a.def.access, AccessKind::Rw | AccessKind::Wo) {
            continue;
        }
        let variant = format_ident!("{}", to_camel_case(&a.field_name.to_string()));
        let fname = &a.field_name;
        let index = a.index;
        let count_u8 = a.def.count as u8;
        let ty = rust_repr_type(&a.def.element_type);
        let doc = format!(
            "`{}[subindex]` (0x{:04X}) was written; carries (subindex, current value).",
            fname, index
        );
        change_variants.push(quote! { #[doc = #doc] #variant(u8, #ty) });
        decode_arms.push(quote! {
            (#index, sub) if (1..=#count_u8).contains(&sub) =>
                Some(#change_name::#variant(sub, self.#fname[(sub as usize) - 1])),
        });
    }

    let change_doc = format!(
        "Typed OD change, decoded from an `OdEvent` by [`{name}::decode_event`] \
         (usually via `node.next_change()`). One variant per writable application OD entry."
    );

    let tc = tpdo_count;
    let rc = rpdo_count;
    let node_alias = format_ident!("{}Node", name);
    let alias_doc = format!(
        "[`Node`](canopen_core::node::Node) preconfigured for [`{name}`] \
         ({tc} TPDO, {rc} RPDO, {sdo_count} extra SDO server(s))."
    );

    let eds_compressed_bytes = &eds_compressed;
    let meta_len = all_meta_entries.len();

    let dsl_max_mappings = crate::dsl::PDO_MAX_MAPPINGS;
    let dsl_max_payload_bits = crate::dsl::PDO_MAX_PAYLOAD_BITS;
    let limit_assertions = quote! {
        const _: () = ::core::assert!(
            canopen_core::pdo::PDO_MAX_MAPPINGS == #dsl_max_mappings,
            "canopen-derive and canopen-core disagree on PDO_MAX_MAPPINGS"
        );
        const _: () = ::core::assert!(
            canopen_core::pdo::PDO_MAX_PAYLOAD_BITS == #dsl_max_payload_bits,
            "canopen-derive and canopen-core disagree on PDO_MAX_PAYLOAD_BITS"
        );
    };

    quote! {
        #limit_assertions

        #comm_defaults_const

        #comm_struct_def

        #[derive(Clone)]
        #vis struct #name {
            #(#struct_fields,)*
            #(#array_struct_fields,)*
        }

        static #meta_name: [canopen_core::od::OdEntryMeta; #meta_len] = [
            #(#all_meta_entries,)*
        ];

        impl #name {
            /// EDS (Electronic Data Sheet) content for this object dictionary (uncompressed).
            pub const EDS: &'static str = #eds_content;

            /// Deflate-compressed EDS content, served via 0x1021 (Store EDS).
            pub const EDS_COMPRESSED: &'static [u8] = &[#(#eds_compressed_bytes),*];

            /// Number of declared TPDOs.
            pub const TPDO_COUNT: usize = #tc;
            /// Number of declared RPDOs.
            pub const RPDO_COUNT: usize = #rc;
            /// Number of additional SDO servers (0x1201+); default 0x1200 not counted.
            pub const SDO_COUNT: usize = #sdo_count;
            /// Number of declared 0x1016 consumer heartbeat entries.
            pub const HB_COUNT: usize = #hb_count;

            #(#addr_consts)*

            pub fn new() -> Self {
                Self {
                    #(#field_defaults,)*
                    #(#array_field_defaults,)*
                }
            }
        }

        impl canopen_core::od::ObjectDictionary for #name {
            type Comm = #comm_name;
            const COMM_DEFAULTS: canopen_core::comm::CommDefaults = #comm_defaults_name;
            const EDS_COMPRESSED: Option<&'static [u8]> = Some(Self::EDS_COMPRESSED);
            const HAS_EXTERNAL_OBJECTS: bool = #has_external_objects;
            const HAS_SNAPSHOT_UPLOADS: bool = #has_snapshot_uploads;

            fn lookup(&self, index: u16, subindex: u8) -> Option<&'static canopen_core::od::OdEntryMeta> {
                #meta_name.iter().find(|e| e.index == index && e.subindex == subindex)
            }

            fn read(&self, index: u16, subindex: u8, buf: &mut [u8]) -> Result<usize, canopen_core::od::OdError> {
                if buf.len() < 8 {
                    if let Some(meta) = self.lookup(index, subindex) {
                        if meta.access != canopen_core::od::AccessType::Wo
                            && meta.data_type.size().is_some_and(|size| size > buf.len())
                        {
                            return Err(canopen_core::od::OdError::ValueTooLong);
                        }
                    }
                }
                match (index, subindex) {
                    #(#read_arms)*
                    #(#array_read_arms)*
                    _ => Err(canopen_core::od::OdError::NotFound),
                }
            }

            fn write(&mut self, index: u16, subindex: u8, data: &[u8]) -> Result<(), canopen_core::od::OdError> {
                match (index, subindex) {
                    #(#write_arms)*
                    #(#array_write_arms)*
                    _ => Err(canopen_core::od::OdError::NotFound),
                }
            }

            fn write_local(&mut self, index: u16, subindex: u8, data: &[u8]) -> Result<(), canopen_core::od::OdError> {
                match (index, subindex) {
                    #(#write_local_arms)*
                    #(#array_write_local_arms)*
                    _ => Err(canopen_core::od::OdError::NotFound),
                }
            }

            fn sub_count(&self, index: u16) -> Option<u8> {
                match index {
                    #(#sub_count_arms)*
                    _ => None,
                }
            }

            #[inline]
            fn is_external(&self, index: u16, subindex: u8) -> bool {
                match (index, subindex) {
                    #(#is_external_arms)*
                    _ => false,
                }
            }

            #[inline]
            fn upload_policy(&self, index: u16, subindex: u8) -> canopen_core::od::UploadPolicy {
                match (index, subindex) {
                    #(#upload_policy_arms)*
                    _ => match self.lookup(index, subindex) {
                        Some(m) if m.access == canopen_core::od::AccessType::Const => {
                            canopen_core::od::UploadPolicy::Const
                        }
                        _ => canopen_core::od::UploadPolicy::Versioned,
                    },
                }
            }

            #read_chunk_impl

            #validate_write_impl
        }

        #[doc = #change_doc]
        #[derive(Clone, Copy, Debug, PartialEq)]
        #vis enum #change_name {
            #(#change_variants,)*
        }

        impl canopen_core::od::OdChanges for #name {
            type Change = #change_name;

            fn decode_event(&self, event: canopen_core::od::OdEvent) -> Option<#change_name> {
                match event.source {
                    canopen_core::od::OdEventSource::Sdo
                    | canopen_core::od::OdEventSource::Rpdo => {}
                    _ => return None,
                }
                match (event.index, event.subindex) {
                    #(#decode_arms)*
                    _ => None,
                }
            }
        }

        #[doc = #alias_doc]
        #vis type #node_alias = canopen_core::node::Node<#name, #tc, #rc, #sdo_count>;
    }
}

/// `echo_in` → `EchoIn` (for change enum variant names).
fn to_camel_case(name: &str) -> String {
    let variant: String = name
        .split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect();
    if syn::parse_str::<syn::Ident>(&variant).is_ok() {
        variant
    } else {
        format!("Field{variant}")
    }
}

fn to_screaming_snake(name: &str) -> String {
    let mut result = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            result.push('_');
        }
        result.push(c.to_ascii_uppercase());
    }
    result
}
