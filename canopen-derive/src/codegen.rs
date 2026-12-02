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
            EntryKind::Array(_) => {
                // Arrays are handled separately in codegen
            }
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

/// Resolve PDO field names to (index, subindex, bit_length) using the flat entry list.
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
            .ok_or_else(|| format!(
                "{pdo_label} references unknown field `{field_name}`. \
                 Make sure it is defined as a VAR or RECORD sub-entry in the OD.",
            ))?;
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

pub fn generate(od: OdDefinition) -> TokenStream {
    let flat = flatten(&od.entries);
    let all_mappings = match od
        .pdos
        .iter()
        .map(|pdo| resolve_pdo_mappings(pdo, &flat))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(mappings) => mappings,
        Err(error) => return syn::Error::new(od.name.span(), error).to_compile_error(),
    };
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
    let arrays = collect_arrays(&od.entries);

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
    let has_pdos = tpdo_count > 0 || rpdo_count > 0;

    // Reject duplicate PDO numbers (they would collide on OD comm/mapping indices)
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
            .filter_map(|(definition, mappings)| (definition.direction == direction).then_some(mappings))
            .collect::<Vec<_>>()
    };
    let tpdo_resolved = mappings_for(PdoDirection::Tpdo);
    let rpdo_resolved = mappings_for(PdoDirection::Rpdo);

    // ---- Additional SDO servers (0x1201+) ----
    let sdo_servers = &od.sdo_servers;
    let sdo_count = sdo_servers.len();

    // Reject duplicate server numbers (they map to the same OD record).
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
    // Compile-time COB-ID collision check. Every rx/tx slot — including the
    // default server's node-relative 0x600/0x580 + node_id — is compared against
    // every other. Two slots collide statically when they are the same *kind*
    // (both absolute, or both node-relative) and share a value: absolute-equals,
    // node-relative-base-equals (collides for every node id), and a rx == tx
    // within one server. This catches node-relative shadowing of the default
    // server. The residual mixed absolute-vs-node-relative case depends on the
    // runtime node id and is enforced by `Node::new`'s assert.
    {
        // (is_node_relative, value, human label)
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
    // A resolved-COB-ID expression (u16) for a spec: absolute value as-is, or
    // node-relative base folded against `node_id` at runtime.
    let resolve_cob = |spec: CobIdSpec| -> TokenStream {
        match spec {
            CobIdSpec::Absolute(id) => {
                let id = id as u16;
                quote! { #id }
            }
            CobIdSpec::NodeRelative(base) => {
                let base = base as u16;
                quote! { (#base + node_id.raw() as u16) }
            }
        }
    };
    // Struct field default (u32) for the OD's stored COB-ID: absolute value, or
    // 0 for node-relative (resolved into the field by store_sdo_server_cob_ids).
    let sdo_server_struct_fields: Vec<TokenStream> = if sdo_count > 0 {
        vec![
            quote! { pub sdo_server_cob_rx: [u32; #sdo_count] },
            quote! { pub sdo_server_cob_tx: [u32; #sdo_count] },
        ]
    } else {
        Vec::new()
    };
    let sdo_server_field_defaults: Vec<TokenStream> = if sdo_count > 0 {
        let rx: Vec<TokenStream> = sdo_servers
            .iter()
            .map(|s| match s.cob_rx {
                CobIdSpec::Absolute(id) => quote! { #id },
                CobIdSpec::NodeRelative(_) => quote! { 0 },
            })
            .collect();
        let tx: Vec<TokenStream> = sdo_servers
            .iter()
            .map(|s| match s.cob_tx {
                CobIdSpec::Absolute(id) => quote! { #id },
                CobIdSpec::NodeRelative(_) => quote! { 0 },
            })
            .collect();
        vec![
            quote! { sdo_server_cob_rx: [#(#rx),*] },
            quote! { sdo_server_cob_tx: [#(#tx),*] },
        ]
    } else {
        Vec::new()
    };
    // Resolved-config items for the `sdo_server_configs` method / config source.
    let sdo_config_items: Vec<TokenStream> = sdo_servers
        .iter()
        .map(|s| {
            let number = s.number;
            let rx = resolve_cob(s.cob_rx);
            let tx = resolve_cob(s.cob_tx);
            quote! {
                canopen_core::sdo::SdoServerConfig { number: #number, cob_rx: #rx, cob_tx: #tx }
            }
        })
        .collect();
    // Mirror-back statements for store_sdo_server_cob_ids.
    let sdo_store_items: Vec<TokenStream> = sdo_servers
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let rx = resolve_cob(s.cob_rx);
            let tx = resolve_cob(s.cob_tx);
            quote! {
                self.sdo_server_cob_rx[#i] = (#rx) as u32;
                self.sdo_server_cob_tx[#i] = (#tx) as u32;
            }
        })
        .collect();

    // ---- Generate user-defined struct fields ----
    let struct_fields: Vec<TokenStream> = flat
        .iter()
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

    // Track whether any field has a non-const default (non-empty string literal)
    let _has_nonconst_default = flat.iter().any(|e| {
        let ty_str = e.var.type_name.to_string();
        if ty_str == "visible_string" {
            // If there's a string default value, it's non-const
            e.var.default_value.is_some()
        } else {
            false
        }
    });

    let field_defaults: Vec<TokenStream> = flat
        .iter()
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
                // No default provided — use zero/default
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

    // ---- Generate array struct fields and defaults ----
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

    // ---- Generate array read/write/meta ----
    let mut array_read_arms: Vec<TokenStream> = Vec::new();
    let mut array_write_arms: Vec<TokenStream> = Vec::new();
    let mut array_meta_entries: Vec<TokenStream> = Vec::new();

    // Record sub0 ("highest sub-index supported", u8, ro). CiA 301 requires
    // it and the exported EDS declares it; the DSL rejects a declared `[0]`.
    for entry in &od.entries {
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

        // sub0: number of entries (u8, ro)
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

        // sub1..N: array elements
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

        // Read arm with range match
        if matches!(a.def.access, AccessKind::Wo) {
            array_read_arms.push(quote! {
                (#index, sub @ 1..=#count) => Err(canopen_core::od::OdError::WriteOnly),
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

        // Write arm with range match
        if matches!(a.def.access, AccessKind::Ro | AccessKind::Const) {
            array_write_arms.push(quote! {
                (#index, sub @ 1..=#count) => Err(canopen_core::od::OdError::ReadOnly),
            });
        } else if ty_str == "bool" {
            array_write_arms.push(quote! {
                (#index, sub @ 1..=#count) => {
                    if data.len() != 1 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                    self.#fname[(sub as usize) - 1] = data[0] != 0;
                    Ok(())
                }
            });
        } else if size == 1 {
            array_write_arms.push(quote! {
                (#index, sub @ 1..=#count) => {
                    if data.len() != 1 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                    self.#fname[(sub as usize) - 1] = data[0] as #ty;
                    Ok(())
                }
            });
        } else if size == 3 {
            // i24/u24: 3 wire bytes into a 4-byte Rust repr, sign/zero-extended.
            let ext = if ty_str == "i24" {
                quote! { if (data[2] & 0x80) != 0 { 0xFF } else { 0x00 } }
            } else {
                quote! { 0x00 }
            };
            array_write_arms.push(quote! {
                (#index, sub @ 1..=#count) => {
                    if data.len() != 3 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                    let ext: u8 = #ext;
                    self.#fname[(sub as usize) - 1] = <#ty>::from_le_bytes([data[0], data[1], data[2], ext]);
                    Ok(())
                }
            });
        } else {
            array_write_arms.push(quote! {
                (#index, sub @ 1..=#count) => {
                    if data.len() != #size { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                    let mut arr = [0u8; #size];
                    arr.copy_from_slice(&data[..#size]);
                    self.#fname[(sub as usize) - 1] = #ty::from_le_bytes(arr);
                    Ok(())
                }
            });
        }
    }

    // ---- Generate PDO struct fields and defaults ----
    let pdo_struct_fields = if has_pdos {
        let tc = tpdo_count;
        let rc = rpdo_count;
        let mut fields = Vec::new();
        if tc > 0 {
            fields.push(quote! { pub tpdo_cob_id: [u32; #tc] });
            fields.push(quote! { pub tpdo_transmission_type: [u8; #tc] });
            fields.push(quote! { pub tpdo_inhibit_time: [u16; #tc] });
            fields.push(quote! { pub tpdo_event_timer: [u16; #tc] });
            fields.push(quote! { pub tpdo_mapping_count: [u8; #tc] });
            fields.push(
                quote! { pub tpdo_mappings: [[u32; canopen_core::pdo::PDO_MAX_MAPPINGS]; #tc] },
            );
        }
        if rc > 0 {
            fields.push(quote! { pub rpdo_cob_id: [u32; #rc] });
            fields.push(quote! { pub rpdo_transmission_type: [u8; #rc] });
            // CiA 301 event timer (comm param sub 5): RPDO deadline monitoring, ms.
            fields.push(quote! { pub rpdo_deadline: [u16; #rc] });
            fields.push(quote! { pub rpdo_mapping_count: [u8; #rc] });
            fields.push(
                quote! { pub rpdo_mappings: [[u32; canopen_core::pdo::PDO_MAX_MAPPINGS]; #rc] },
            );
        }
        fields
    } else {
        Vec::new()
    };

    let pdo_field_defaults = if has_pdos {
        let mut defaults = Vec::new();
        if tpdo_count > 0 {
            // Build arrays of default values from the PdoDef list
            let cob_ids: Vec<TokenStream> = tpdo_defs
                .iter()
                .map(|p| {
                    match p.cob_id {
                        Some(CobIdSpec::Absolute(id)) => quote! { #id },
                        // 0 = resolved at runtime with node_id (predefined
                        // default or node-relative base)
                        Some(CobIdSpec::NodeRelative(base)) => {
                            let flags = base & 0xC000_0000;
                            quote! { #flags }
                        }
                        None => quote! { 0 },
                    }
                })
                .collect();
            let tt: Vec<u8> = tpdo_defs.iter().map(|p| p.transmission_type).collect();
            let inh: Vec<u16> = tpdo_defs.iter().map(|p| p.inhibit_time).collect();
            let evt: Vec<u16> = tpdo_defs.iter().map(|p| p.event_timer).collect();
            let map_counts: Vec<u8> = tpdo_resolved.iter().map(|m| m.len() as u8).collect();
            let map_arrays: Vec<TokenStream> = tpdo_resolved
                .iter()
                .map(|mappings| {
                    let mut vals = [0u32; PDO_MAX_MAPPINGS];
                    for (i, m) in mappings.iter().enumerate() {
                        vals[i] = m.raw();
                    }
                    let v = vals;
                    quote! { [#(#v),*] }
                })
                .collect();

            defaults.push(quote! { tpdo_cob_id: [#(#cob_ids),*] });
            defaults.push(quote! { tpdo_transmission_type: [#(#tt),*] });
            defaults.push(quote! { tpdo_inhibit_time: [#(#inh),*] });
            defaults.push(quote! { tpdo_event_timer: [#(#evt),*] });
            defaults.push(quote! { tpdo_mapping_count: [#(#map_counts),*] });
            defaults.push(quote! { tpdo_mappings: [#(#map_arrays),*] });
        }
        if rpdo_count > 0 {
            let cob_ids: Vec<TokenStream> = rpdo_defs
                .iter()
                .map(|p| match p.cob_id {
                    Some(CobIdSpec::Absolute(id)) => quote! { #id },
                    Some(CobIdSpec::NodeRelative(base)) => {
                        let flags = base & 0xC000_0000;
                        quote! { #flags }
                    }
                    None => quote! { 0 },
                })
                .collect();
            let tt: Vec<u8> = rpdo_defs.iter().map(|p| p.transmission_type).collect();
            let deadline: Vec<u16> = rpdo_defs.iter().map(|p| p.event_timer).collect();
            let map_counts: Vec<u8> = rpdo_resolved.iter().map(|m| m.len() as u8).collect();
            let map_arrays: Vec<TokenStream> = rpdo_resolved
                .iter()
                .map(|mappings| {
                    let mut vals = [0u32; PDO_MAX_MAPPINGS];
                    for (i, m) in mappings.iter().enumerate() {
                        vals[i] = m.raw();
                    }
                    let v = vals;
                    quote! { [#(#v),*] }
                })
                .collect();

            defaults.push(quote! { rpdo_cob_id: [#(#cob_ids),*] });
            defaults.push(quote! { rpdo_transmission_type: [#(#tt),*] });
            defaults.push(quote! { rpdo_deadline: [#(#deadline),*] });
            defaults.push(quote! { rpdo_mapping_count: [#(#map_counts),*] });
            defaults.push(quote! { rpdo_mappings: [#(#map_arrays),*] });
        }
        defaults
    } else {
        Vec::new()
    };

    // ---- Generate metadata table for user entries ----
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

    // ---- Generate PDO metadata + read/write arms ----
    let mut pdo_read_arms: Vec<TokenStream> = Vec::new();
    let mut pdo_write_arms: Vec<TokenStream> = Vec::new();
    let mut pdo_sub_counts: std::collections::HashMap<u16, u8> = std::collections::HashMap::new();

    // Helper: generate metadata, read/write for one TPDO communication parameter record
    for (i, pdo) in tpdo_defs.iter().enumerate() {
        let comm_idx = 0x1800u16 + (pdo.number - 1) as u16;
        let map_idx = 0x1A00u16 + (pdo.number - 1) as u16;
        let n = i; // array index

        // Comm params: sub0=highest_subindex(ro), sub1=cob_id(rw), sub2=tt(rw), sub3=inhibit(rw), sub5=event_timer(rw)
        pdo_sub_counts.insert(comm_idx, 5);

        // sub 0: highest subindex = 5
        all_meta_entries.push(gen_pdo_meta(comm_idx, 0, "U8", "Ro", "highest_subindex"));
        pdo_read_arms.push(quote! { (#comm_idx, 0) => { buf[0] = 5; Ok(1) } });
        pdo_write_arms.push(quote! { (#comm_idx, 0) => Err(canopen_core::od::OdError::ReadOnly), });

        // sub 1: cob_id (u32)
        all_meta_entries.push(gen_pdo_meta(comm_idx, 1, "U32", "Rw", "cob_id"));
        pdo_read_arms.push(quote! {
            (#comm_idx, 1) => {
                let bytes = self.tpdo_cob_id[#n].to_le_bytes();
                buf[..4].copy_from_slice(&bytes);
                Ok(4)
            }
        });
        pdo_write_arms.push(quote! {
            (#comm_idx, 1) => {
                if data.len() != 4 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                let mut arr = [0u8; 4];
                arr.copy_from_slice(&data[..4]);
                self.tpdo_cob_id[#n] = u32::from_le_bytes(arr);
                Ok(())
            }
        });

        // sub 2: transmission_type (u8)
        all_meta_entries.push(gen_pdo_meta(comm_idx, 2, "U8", "Rw", "transmission_type"));
        pdo_read_arms
            .push(quote! { (#comm_idx, 2) => { buf[0] = self.tpdo_transmission_type[#n]; Ok(1) } });
        pdo_write_arms.push(quote! {
            (#comm_idx, 2) => {
                if data.len() != 1 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                // 241..=251 are reserved; 252/253 (RTR) are not implemented.
                if (241..=253).contains(&data[0]) {
                    return Err(canopen_core::od::OdError::ValueRange);
                }
                self.tpdo_transmission_type[#n] = data[0];
                Ok(())
            }
        });

        // sub 3: inhibit_time (u16)
        all_meta_entries.push(gen_pdo_meta(comm_idx, 3, "U16", "Rw", "inhibit_time"));
        pdo_read_arms.push(quote! {
            (#comm_idx, 3) => {
                let bytes = self.tpdo_inhibit_time[#n].to_le_bytes();
                buf[..2].copy_from_slice(&bytes);
                Ok(2)
            }
        });
        pdo_write_arms.push(quote! {
            (#comm_idx, 3) => {
                if data.len() != 2 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                let mut arr = [0u8; 2];
                arr.copy_from_slice(&data[..2]);
                self.tpdo_inhibit_time[#n] = u16::from_le_bytes(arr);
                Ok(())
            }
        });

        // sub 5: event_timer (u16) — sub 4 is reserved
        all_meta_entries.push(gen_pdo_meta(comm_idx, 5, "U16", "Rw", "event_timer"));
        pdo_read_arms.push(quote! {
            (#comm_idx, 5) => {
                let bytes = self.tpdo_event_timer[#n].to_le_bytes();
                buf[..2].copy_from_slice(&bytes);
                Ok(2)
            }
        });
        pdo_write_arms.push(quote! {
            (#comm_idx, 5) => {
                if data.len() != 2 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                let mut arr = [0u8; 2];
                arr.copy_from_slice(&data[..2]);
                self.tpdo_event_timer[#n] = u16::from_le_bytes(arr);
                Ok(())
            }
        });

        // Mapping params. Mutable (CiA 301 dynamic mapping): sub0=count(rw),
        // sub1..64=mapping(rw, guarded by count==0 — the unlock protocol).
        // Immutable (default): whole record is const, SDO writes rejected.
        let mutable = pdo.mapping == MappingKind::Mutable;
        let map_access = if mutable { "Rw" } else { "Const" };
        let max_map_sub = if mutable {
            PDO_MAX_MAPPINGS as u8
        } else {
            tpdo_resolved[i].len() as u8
        };
        pdo_sub_counts.insert(map_idx, max_map_sub);

        // sub 0: mapping count
        all_meta_entries.push(gen_pdo_meta(map_idx, 0, "U8", map_access, "mapping_count"));
        pdo_read_arms
            .push(quote! { (#map_idx, 0) => { buf[0] = self.tpdo_mapping_count[#n]; Ok(1) } });
        pdo_write_arms.push(if mutable {
            quote! {
                (#map_idx, 0) => {
                    if data.len() != 1 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                    if data[0] as usize > canopen_core::pdo::PDO_MAX_MAPPINGS {
                        return Err(canopen_core::od::OdError::ValueRange);
                    }
                    let mut total_bits = 0usize;
                    let mut j = 0usize;
                    while j < data[0] as usize {
                        canopen_core::pdo::engine::validate_mapping_target(self, self.tpdo_mappings[#n][j], false)?;
                        total_bits += (self.tpdo_mappings[#n][j] & 0xFF) as usize;
                        j += 1;
                    }
                    if total_bits > canopen_core::pdo::PDO_MAX_PAYLOAD_BITS {
                        return Err(canopen_core::od::OdError::Abort(
                            canopen_core::sdo::AbortCode::PdoLengthExceeded.into()
                        ));
                    }
                    self.tpdo_mapping_count[#n] = data[0];
                    Ok(())
                }
            }
        } else {
            quote! { (#map_idx, 0) => Err(canopen_core::od::OdError::ReadOnly), }
        });

        // Immutable mappings only expose the active entries. Mutable mappings
        // expose the full runtime remapping capacity.
        for sub in 1u8..=max_map_sub {
            let arr_idx = (sub - 1) as usize;
            all_meta_entries.push(gen_pdo_meta(
                map_idx,
                sub,
                "U32",
                map_access,
                "mapping_entry",
            ));
            pdo_read_arms.push(quote! {
                (#map_idx, #sub) => {
                    let bytes = self.tpdo_mappings[#n][#arr_idx].to_le_bytes();
                    buf[..4].copy_from_slice(&bytes);
                    Ok(4)
                }
            });
            pdo_write_arms.push(if mutable {
                quote! {
                    (#map_idx, #sub) => {
                        if self.tpdo_mapping_count[#n] != 0 {
                            return Err(canopen_core::od::OdError::ReadOnly);
                        }
                        if data.len() != 4 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                        let mut arr = [0u8; 4];
                        arr.copy_from_slice(&data[..4]);
                        let mapping = u32::from_le_bytes(arr);
                        if (mapping & 0xFF) as usize > canopen_core::pdo::PDO_MAX_PAYLOAD_BITS {
                            return Err(canopen_core::od::OdError::ValueRange);
                        }
                        self.tpdo_mappings[#n][#arr_idx] = mapping;
                        Ok(())
                    }
                }
            } else {
                quote! { (#map_idx, #sub) => Err(canopen_core::od::OdError::ReadOnly), }
            });
        }
    }

    // RPDO: no inhibit_time (sub 3 unused per CiA 301); sub 5 is the event
    // timer acting as reception deadline monitoring.
    for (i, pdo) in rpdo_defs.iter().enumerate() {
        let comm_idx = 0x1400u16 + (pdo.number - 1) as u16;
        let map_idx = 0x1600u16 + (pdo.number - 1) as u16;
        let n = i;

        pdo_sub_counts.insert(comm_idx, 5);

        // sub 0: highest subindex = 5 (subs 3/4 absent, like sub 4 on TPDOs)
        all_meta_entries.push(gen_pdo_meta(comm_idx, 0, "U8", "Ro", "highest_subindex"));
        pdo_read_arms.push(quote! { (#comm_idx, 0) => { buf[0] = 5; Ok(1) } });
        pdo_write_arms.push(quote! { (#comm_idx, 0) => Err(canopen_core::od::OdError::ReadOnly), });

        // sub 1: cob_id (u32)
        all_meta_entries.push(gen_pdo_meta(comm_idx, 1, "U32", "Rw", "cob_id"));
        pdo_read_arms.push(quote! {
            (#comm_idx, 1) => {
                let bytes = self.rpdo_cob_id[#n].to_le_bytes();
                buf[..4].copy_from_slice(&bytes);
                Ok(4)
            }
        });
        pdo_write_arms.push(quote! {
            (#comm_idx, 1) => {
                if data.len() != 4 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                let mut arr = [0u8; 4];
                arr.copy_from_slice(&data[..4]);
                self.rpdo_cob_id[#n] = u32::from_le_bytes(arr);
                Ok(())
            }
        });

        // sub 2: transmission_type (u8)
        all_meta_entries.push(gen_pdo_meta(comm_idx, 2, "U8", "Rw", "transmission_type"));
        pdo_read_arms
            .push(quote! { (#comm_idx, 2) => { buf[0] = self.rpdo_transmission_type[#n]; Ok(1) } });
        pdo_write_arms.push(quote! {
            (#comm_idx, 2) => {
                if data.len() != 1 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                // 241..=251 are reserved; 252/253 (RTR) are not implemented.
                if (241..=253).contains(&data[0]) {
                    return Err(canopen_core::od::OdError::ValueRange);
                }
                self.rpdo_transmission_type[#n] = data[0];
                Ok(())
            }
        });

        // sub 5: event timer (u16) = reception deadline monitoring, ms
        all_meta_entries.push(gen_pdo_meta(comm_idx, 5, "U16", "Rw", "deadline"));
        pdo_read_arms.push(quote! {
            (#comm_idx, 5) => {
                let bytes = self.rpdo_deadline[#n].to_le_bytes();
                buf[..2].copy_from_slice(&bytes);
                Ok(2)
            }
        });
        pdo_write_arms.push(quote! {
            (#comm_idx, 5) => {
                if data.len() != 2 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                let mut arr = [0u8; 2];
                arr.copy_from_slice(&data[..2]);
                self.rpdo_deadline[#n] = u16::from_le_bytes(arr);
                Ok(())
            }
        });

        // Mapping params — same mutable/immutable split as TPDOs above.
        let mutable = pdo.mapping == MappingKind::Mutable;
        let map_access = if mutable { "Rw" } else { "Const" };
        let max_map_sub = if mutable {
            PDO_MAX_MAPPINGS as u8
        } else {
            rpdo_resolved[i].len() as u8
        };
        pdo_sub_counts.insert(map_idx, max_map_sub);

        all_meta_entries.push(gen_pdo_meta(map_idx, 0, "U8", map_access, "mapping_count"));
        pdo_read_arms
            .push(quote! { (#map_idx, 0) => { buf[0] = self.rpdo_mapping_count[#n]; Ok(1) } });
        pdo_write_arms.push(if mutable {
            quote! {
                (#map_idx, 0) => {
                    if data.len() != 1 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                    if data[0] as usize > canopen_core::pdo::PDO_MAX_MAPPINGS {
                        return Err(canopen_core::od::OdError::ValueRange);
                    }
                    let mut total_bits = 0usize;
                    let mut j = 0usize;
                    while j < data[0] as usize {
                        canopen_core::pdo::engine::validate_mapping_target(self, self.rpdo_mappings[#n][j], true)?;
                        total_bits += (self.rpdo_mappings[#n][j] & 0xFF) as usize;
                        j += 1;
                    }
                    if total_bits > canopen_core::pdo::PDO_MAX_PAYLOAD_BITS {
                        return Err(canopen_core::od::OdError::Abort(
                            canopen_core::sdo::AbortCode::PdoLengthExceeded.into()
                        ));
                    }
                    self.rpdo_mapping_count[#n] = data[0];
                    Ok(())
                }
            }
        } else {
            quote! { (#map_idx, 0) => Err(canopen_core::od::OdError::ReadOnly), }
        });

        for sub in 1u8..=max_map_sub {
            let arr_idx = (sub - 1) as usize;
            all_meta_entries.push(gen_pdo_meta(
                map_idx,
                sub,
                "U32",
                map_access,
                "mapping_entry",
            ));
            pdo_read_arms.push(quote! {
                (#map_idx, #sub) => {
                    let bytes = self.rpdo_mappings[#n][#arr_idx].to_le_bytes();
                    buf[..4].copy_from_slice(&bytes);
                    Ok(4)
                }
            });
            pdo_write_arms.push(if mutable {
                quote! {
                    (#map_idx, #sub) => {
                        if self.rpdo_mapping_count[#n] != 0 {
                            return Err(canopen_core::od::OdError::ReadOnly);
                        }
                        if data.len() != 4 { return Err(canopen_core::od::OdError::DataTypeMismatch); }
                        let mut arr = [0u8; 4];
                        arr.copy_from_slice(&data[..4]);
                        let mapping = u32::from_le_bytes(arr);
                        if (mapping & 0xFF) as usize > canopen_core::pdo::PDO_MAX_PAYLOAD_BITS {
                            return Err(canopen_core::od::OdError::ValueRange);
                        }
                        self.rpdo_mappings[#n][#arr_idx] = mapping;
                        Ok(())
                    }
                }
            } else {
                quote! { (#map_idx, #sub) => Err(canopen_core::od::OdError::ReadOnly), }
            });
        }
    }

    // ---- Additional SDO server records (0x1201+) read/write/meta ----
    // Record layout (CiA 301 0x1200+): sub0 highest-sub = 2, sub1 COB-ID
    // client→server, sub2 COB-ID server→client. All read-only (const, never
    // remappable at runtime — see `_Tasks/additional-sdo-servers.md`). Stored
    // COB-IDs are mirrored in by `store_sdo_server_cob_ids` so node-relative
    // values read back resolved.
    for (i, s) in sdo_servers.iter().enumerate() {
        let idx = 0x1200u16 + (s.number - 1);
        pdo_sub_counts.insert(idx, 2);

        all_meta_entries.push(gen_pdo_meta(idx, 0, "U8", "Ro", "highest_subindex"));
        pdo_read_arms.push(quote! { (#idx, 0) => { buf[0] = 2; Ok(1) } });
        pdo_write_arms.push(quote! { (#idx, 0) => Err(canopen_core::od::OdError::ReadOnly), });

        all_meta_entries.push(gen_pdo_meta(idx, 1, "U32", "Ro", "cob_id_client_to_server"));
        pdo_read_arms.push(quote! {
            (#idx, 1) => {
                let bytes = self.sdo_server_cob_rx[#i].to_le_bytes();
                buf[..4].copy_from_slice(&bytes);
                Ok(4)
            }
        });
        pdo_write_arms.push(quote! { (#idx, 1) => Err(canopen_core::od::OdError::ReadOnly), });

        all_meta_entries.push(gen_pdo_meta(idx, 2, "U32", "Ro", "cob_id_server_to_client"));
        pdo_read_arms.push(quote! {
            (#idx, 2) => {
                let bytes = self.sdo_server_cob_tx[#i].to_le_bytes();
                buf[..4].copy_from_slice(&bytes);
                Ok(4)
            }
        });
        pdo_write_arms.push(quote! { (#idx, 2) => Err(canopen_core::od::OdError::ReadOnly), });
    }

    // ---- Generate user-entry read/write arms ----
    let read_arms: Vec<TokenStream> = flat
        .iter()
        .map(|e| {
            let index = e.index;
            let subindex = e.subindex;
            let fname = &e.field_name;
            let ty_str = e.var.type_name.to_string();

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

    let write_arms: Vec<TokenStream> = flat
        .iter()
        .map(|e| {
            let index = e.index;
            let subindex = e.subindex;
            let fname = &e.field_name;
            let ty = rust_repr_type(&e.var.type_name);
            let ty_str = e.var.type_name.to_string();

            if matches!(e.var.access, AccessKind::Ro | AccessKind::Const) {
                return quote! {
                    (#index, #subindex) => Err(canopen_core::od::OdError::ReadOnly),
                };
            }

            if is_variable_length_type(&ty_str) {
                if use_alloc {
                    if ty_str == "visible_string" {
                        return quote! {
                            (#index, #subindex) => {
                                let s = core::str::from_utf8(data)
                                    .map_err(|_| canopen_core::od::OdError::DataTypeMismatch)?;
                                self.#fname.clear();
                                self.#fname.push_str(s);
                                Ok(())
                            }
                        };
                    } else {
                        return quote! {
                            (#index, #subindex) => {
                                self.#fname.clear();
                                self.#fname.extend_from_slice(data);
                                Ok(())
                            }
                        };
                    }
                } else {
                    if ty_str == "visible_string" {
                        return quote! {
                            (#index, #subindex) => {
                                let s = core::str::from_utf8(data)
                                    .map_err(|_| canopen_core::od::OdError::DataTypeMismatch)?;
                                // Check before clearing: a rejected write must keep the old value.
                                if s.len() > self.#fname.capacity() {
                                    return Err(canopen_core::od::OdError::ValueTooLong);
                                }
                                self.#fname.clear();
                                self.#fname.push_str(s)
                                    .map_err(|_| canopen_core::od::OdError::ValueTooLong)?;
                                Ok(())
                            }
                        };
                    } else {
                        return quote! {
                            (#index, #subindex) => {
                                // Check before clearing: a rejected write must keep the old value.
                                if data.len() > self.#fname.capacity() {
                                    return Err(canopen_core::od::OdError::ValueTooLong);
                                }
                                self.#fname.clear();
                                self.#fname.extend_from_slice(data)
                                    .map_err(|_| canopen_core::od::OdError::ValueTooLong)?;
                                Ok(())
                            }
                        };
                    }
                }
            }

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
                // i24/u24: 3 wire bytes into a 4-byte Rust repr, sign/zero-extended.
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
        })
        .collect();

    // ---- Generate sub_count ----
    let mut sub_counts: std::collections::HashMap<u16, u8> = std::collections::HashMap::new();
    for e in &flat {
        let counter = sub_counts.entry(e.index).or_insert(0);
        if e.subindex > *counter {
            *counter = e.subindex;
        }
    }
    // Merge PDO sub counts
    for (idx, max_sub) in &pdo_sub_counts {
        sub_counts.insert(*idx, *max_sub);
    }
    // Merge array sub counts
    for a in &arrays {
        sub_counts.insert(a.index, a.def.count as u8);
    }
    let sub_count_arms: Vec<TokenStream> = sub_counts
        .iter()
        .map(|(index, max_sub)| {
            quote! { #index => Some(#max_sub), }
        })
        .collect();

    // ---- Generate optional validate_write override ----
    let validate_write_impl = if let Some(fn_name) = &od.validate_write_fn {
        quote! {
            fn validate_write(&self, index: u16, subindex: u8, data: &[u8]) -> Result<(), canopen_core::od::OdError> {
                self.#fn_name(index, subindex, data)
            }
        }
    } else {
        quote! {}
    };

    // ---- Generate PDO config helper methods ----
    let pdo_helper_methods = if has_pdos {
        let tc = tpdo_count;
        let rc = rpdo_count;

        // Generate tpdo_configs() method body
        let tpdo_config_items: Vec<TokenStream> = tpdo_defs.iter().enumerate().map(|(i, pdo)| {
            let n = pdo.number;
            // Node-relative defaults store only the communication flags
            // until Node::new writes the resolved COB-ID back to the OD.
            let (unresolved_raw, default_cob) = match pdo.cob_id {
                Some(CobIdSpec::NodeRelative(base)) => {
                    let flags = base & 0xC000_0000;
                    let base = (base & 0x7ff) as u16;
                    (flags, quote! {{
                        let id = #base + u16::from(node_id.raw());
                        assert!(id <= 0x7ff, "node-relative PDO COB-ID exceeds the standard CAN range");
                        id
                    }})
                }
                _ if n <= 4 => {
                    let base: u16 = 0x180 + (n - 1) * 0x100;
                    (0, quote! { #base + node_id.raw() as u16 })
                }
                _ => (0, quote! { 0u16 }),
            };
            quote! {
                {
                    let raw = self.tpdo_cob_id[#i];
                    let cob_id = if raw == #unresolved_raw {
                        #default_cob
                    } else {
                        (raw & 0x7FF) as u16
                    };
                    let enabled = (raw & 0x8000_0000) == 0 && cob_id != 0;

                    let mut mappings = canopen_core::pdo::heapless_vec_new();
                    let count = self.tpdo_mapping_count[#i] as usize;
                    let mut j = 0;
                    while j < count && j < canopen_core::pdo::PDO_MAX_MAPPINGS {
                        let _ = canopen_core::pdo::heapless_vec_push(&mut mappings,
                            canopen_core::pdo::PdoMapping::from_mapping_value(self.tpdo_mappings[#i][j]));
                        j += 1;
                    }

                    canopen_core::pdo::TpdoConfig {
                        od_number: #n,
                        cob_id,
                        transmission_type: self.tpdo_transmission_type[#i],
                        inhibit_time_100us: self.tpdo_inhibit_time[#i],
                        event_timer_ms: self.tpdo_event_timer[#i],
                        mappings,
                        enabled,
                    }
                }
            }
        }).collect();

        let rpdo_config_items: Vec<TokenStream> = rpdo_defs.iter().enumerate().map(|(i, pdo)| {
            let n = pdo.number;
            let (unresolved_raw, default_cob) = match pdo.cob_id {
                Some(CobIdSpec::NodeRelative(base)) => {
                    let flags = base & 0xC000_0000;
                    let base = (base & 0x7ff) as u16;
                    (flags, quote! {{
                        let id = #base + u16::from(node_id.raw());
                        assert!(id <= 0x7ff, "node-relative PDO COB-ID exceeds the standard CAN range");
                        id
                    }})
                }
                _ if n <= 4 => {
                    let base: u16 = 0x200 + (n - 1) * 0x100;
                    (0, quote! { #base + node_id.raw() as u16 })
                }
                _ => (0, quote! { 0u16 }),
            };
            quote! {
                {
                    let raw = self.rpdo_cob_id[#i];
                    let cob_id = if raw == #unresolved_raw {
                        #default_cob
                    } else {
                        (raw & 0x7FF) as u16
                    };
                    let enabled = (raw & 0x8000_0000) == 0 && cob_id != 0;

                    let mut mappings = canopen_core::pdo::heapless_vec_new();
                    let count = self.rpdo_mapping_count[#i] as usize;
                    let mut j = 0;
                    while j < count && j < canopen_core::pdo::PDO_MAX_MAPPINGS {
                        let _ = canopen_core::pdo::heapless_vec_push(&mut mappings,
                            canopen_core::pdo::PdoMapping::from_mapping_value(self.rpdo_mappings[#i][j]));
                        j += 1;
                    }

                    canopen_core::pdo::RpdoConfig {
                        od_number: #n,
                        cob_id,
                        transmission_type: self.rpdo_transmission_type[#i],
                        deadline_ms: self.rpdo_deadline[#i],
                        mappings,
                        enabled,
                    }
                }
            }
        }).collect();

        quote! {
            pub const TPDO_COUNT: usize = #tc;
            pub const RPDO_COUNT: usize = #rc;

            /// Build TPDO configs from current OD values.
            /// COB-IDs of 0 are resolved to predefined defaults using `node_id`.
            pub fn tpdo_configs(&self, node_id: canopen_core::cobid::NodeId) -> [canopen_core::pdo::TpdoConfig; #tc] {
                [#(#tpdo_config_items),*]
            }

            /// Build RPDO configs from current OD values.
            pub fn rpdo_configs(&self, node_id: canopen_core::cobid::NodeId) -> [canopen_core::pdo::RpdoConfig; #rc] {
                [#(#rpdo_config_items),*]
            }
        }
    } else {
        quote! {}
    };

    // Add array metadata entries
    all_meta_entries.extend(array_meta_entries);

    // ---- Generate 0x1021 (Store EDS) and 0x1022 (Store Format) ----
    // These auto-entries expose the compressed EDS content via SDO for device self-description.
    let eds_compressed_len = eds_compressed.len() as u16;
    let eds_compressed_bytes = &eds_compressed;
    all_meta_entries.push(quote! {
        canopen_core::od::OdEntryMeta {
            index: 0x1021, subindex: 0,
            data_type: canopen_core::datatypes::DataType::Domain,
            access: canopen_core::od::AccessType::Ro,
            pdo_mappable: false,
            name: "store_eds",
            max_size: Some(#eds_compressed_len),
        }
    });
    all_meta_entries.push(quote! {
        canopen_core::od::OdEntryMeta {
            index: 0x1022, subindex: 0,
            data_type: canopen_core::datatypes::DataType::U8,
            access: canopen_core::od::AccessType::Ro,
            pdo_mappable: false,
            name: "store_format",
            max_size: None,
        }
    });
    pdo_read_arms.push(quote! {
        (0x1021, 0) => {
            let data = Self::EDS_COMPRESSED;
            let len = data.len();
            if buf.len() < len { return Err(canopen_core::od::OdError::ValueTooLong); }
            buf[..len].copy_from_slice(data);
            Ok(len)
        }
    });
    pdo_read_arms.push(quote! {
        (0x1022, 0) => {
            buf[0] = canopen_core::od::STORE_FORMAT_DEFLATE;
            Ok(1)
        }
    });
    pdo_write_arms.push(quote! {
        (0x1021, 0) => Err(canopen_core::od::OdError::ReadOnly),
    });
    pdo_write_arms.push(quote! {
        (0x1022, 0) => Err(canopen_core::od::OdError::ReadOnly),
    });

    // ---- Generate OD address constants ----
    // One `pub const FIELD: (u16, u8)` per entry, so application code can
    // refer to OD addresses by name instead of magic numbers.
    let mut addr_consts: Vec<TokenStream> = Vec::new();
    for e in &flat {
        let const_name = format_ident!("{}", to_screaming_snake(&e.field_name.to_string()));
        let index = e.index;
        let sub = e.subindex;
        let doc = format!(
            "OD address of `{}` (0x{:04X}:{}).",
            e.field_name, index, sub
        );
        addr_consts.push(quote! {
            #[doc = #doc]
            pub const #const_name: (u16, u8) = (#index, #sub);
        });
    }
    for a in &arrays {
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

    // ---- Generate typed change enum + OdChanges impl ----
    // One variant per writable entry: the protocol stack can only ever modify
    // rw/wo entries (SDO download, RPDO), so events map onto these variants.
    let change_name = format_ident!("{}Change", name);
    let mut change_variants: Vec<TokenStream> = Vec::new();
    let mut decode_arms: Vec<TokenStream> = Vec::new();
    for e in &flat {
        if !matches!(e.var.access, AccessKind::Rw | AccessKind::Wo) {
            continue;
        }
        let variant = format_ident!("{}", to_camel_case(&e.field_name.to_string()));
        let fname = &e.field_name;
        let index = e.index;
        let sub = e.subindex;
        let ty_str = e.var.type_name.to_string();
        if is_variable_length_type(&ty_str) {
            // Value not carried: read `od().field` if needed.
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
         (usually via `node.next_change()`). One variant per writable OD entry."
    );

    // ---- Node type alias + PdoConfigSource impl ----
    let tc = tpdo_count;
    let rc = rpdo_count;
    let node_alias = format_ident!("{}Node", name);
    let alias_doc = format!(
        "[`Node`](canopen_core::node::Node) preconfigured for [`{name}`] \
         ({tc} TPDO, {rc} RPDO, {sdo_count} extra SDO server(s))."
    );

    let pdo_source_impl = if has_pdos {
        quote! {
            impl canopen_core::pdo::PdoConfigSource<#tc, #rc> for #name {
                fn tpdo_configs(&self, node_id: canopen_core::cobid::NodeId) -> [canopen_core::pdo::TpdoConfig; #tc] {
                    #name::tpdo_configs(self, node_id)
                }
                fn rpdo_configs(&self, node_id: canopen_core::cobid::NodeId) -> [canopen_core::pdo::RpdoConfig; #rc] {
                    #name::rpdo_configs(self, node_id)
                }
            }
        }
    } else {
        quote! {
            impl canopen_core::pdo::PdoConfigSource<0, 0> for #name {
                fn tpdo_configs(&self, _node_id: canopen_core::cobid::NodeId) -> [canopen_core::pdo::TpdoConfig; 0] {
                    []
                }
                fn rpdo_configs(&self, _node_id: canopen_core::cobid::NodeId) -> [canopen_core::pdo::RpdoConfig; 0] {
                    []
                }
            }
        }
    };

    // ---- SDO server helper methods, config source, and OD mirror-back ----
    let sdo_helper_methods = quote! {
        /// Number of additional SDO servers (0x1201+); the default server
        /// (0x1200) is not counted.
        pub const SDO_COUNT: usize = #sdo_count;

        /// Resolved additional SDO server configs — node-relative COB-IDs
        /// folded against `node_id`. Empty when no `sdo_server[N]` is declared.
        pub fn sdo_server_configs(
            &self,
            node_id: canopen_core::cobid::NodeId,
        ) -> [canopen_core::sdo::SdoServerConfig; #sdo_count] {
            let _ = node_id;
            [#(#sdo_config_items),*]
        }
    };
    let sdo_source_impl = quote! {
        impl canopen_core::sdo::SdoServerConfigSource<#sdo_count> for #name {
            fn sdo_server_configs(
                &self,
                node_id: canopen_core::cobid::NodeId,
            ) -> [canopen_core::sdo::SdoServerConfig; #sdo_count] {
                #name::sdo_server_configs(self, node_id)
            }
        }
    };
    // Override the ObjectDictionary mirror-back only when there are extra
    // servers (the default trait impl is a no-op otherwise).
    let sdo_store_impl = if sdo_count > 0 {
        quote! {
            fn store_sdo_server_cob_ids(&mut self, node_id: canopen_core::cobid::NodeId) {
                let _ = node_id;
                #(#sdo_store_items)*
            }
        }
    } else {
        quote! {}
    };

    // 0x1001 (error register) is owned by the stack's EMCY producer.
    let error_register_impl = od
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Var(var) if entry.index == 0x1001 && var.type_name == "u8" => {
                let field = &entry.name;
                Some(quote! {
                    fn store_error_register(&mut self, value: u8) {
                        self.#field = value;
                    }
                })
            }
            _ => None,
        })
        .unwrap_or_default();

    // ---- Assemble output ----
    let meta_len = all_meta_entries.len();

    // The proc macro checks mapping counts and payload budgets against its own
    // copies of these constants (it cannot see canopen-core's values at
    // expansion time). Emit a static assertion so the two copies drifting apart
    // is a compile error in the user's crate rather than silently truncated
    // mappings at runtime.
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

        #[derive(Clone)]
        #vis struct #name {
            #(#struct_fields,)*
            #(#array_struct_fields,)*
            #(#pdo_struct_fields,)*
            #(#sdo_server_struct_fields,)*
        }

        static #meta_name: [canopen_core::od::OdEntryMeta; #meta_len] = [
            #(#all_meta_entries,)*
        ];

        impl #name {
            /// EDS (Electronic Data Sheet) content for this object dictionary (uncompressed).
            pub const EDS: &'static str = #eds_content;

            /// Deflate-compressed EDS content, served via 0x1021 (Store EDS).
            pub const EDS_COMPRESSED: &'static [u8] = &[#(#eds_compressed_bytes),*];

            #(#addr_consts)*

            pub fn new() -> Self {
                Self {
                    #(#field_defaults,)*
                    #(#array_field_defaults,)*
                    #(#pdo_field_defaults,)*
                    #(#sdo_server_field_defaults,)*
                }
            }

            #pdo_helper_methods

            #sdo_helper_methods
        }

        impl canopen_core::od::ObjectDictionary for #name {
            fn lookup(&self, index: u16, subindex: u8) -> Option<&'static canopen_core::od::OdEntryMeta> {
                #meta_name.iter().find(|e| e.index == index && e.subindex == subindex)
            }

            fn read(&self, index: u16, subindex: u8, buf: &mut [u8]) -> Result<usize, canopen_core::od::OdError> {
                // Fixed-width arms (including generated communication objects)
                // must not index a caller's undersized output slice. The common
                // SDO/PDO read buffers are >=8 bytes and skip this lookup.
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
                    #(#pdo_read_arms)*
                    _ => Err(canopen_core::od::OdError::NotFound),
                }
            }

            fn write(&mut self, index: u16, subindex: u8, data: &[u8]) -> Result<(), canopen_core::od::OdError> {
                match (index, subindex) {
                    #(#write_arms)*
                    #(#array_write_arms)*
                    #(#pdo_write_arms)*
                    _ => Err(canopen_core::od::OdError::NotFound),
                }
            }

            fn sub_count(&self, index: u16) -> Option<u8> {
                match index {
                    #(#sub_count_arms)*
                    _ => None,
                }
            }

            #validate_write_impl

            #sdo_store_impl

            #error_register_impl
        }

        #[doc = #change_doc]
        #[derive(Clone, Copy, Debug, PartialEq)]
        #vis enum #change_name {
            #(#change_variants,)*
        }

        impl canopen_core::od::OdChanges for #name {
            type Change = #change_name;

            fn decode_event(&self, event: canopen_core::od::OdEvent) -> Option<#change_name> {
                // Only actual OD writes decode into changes; marker events
                // (e.g. RpdoDeadline) address OD entries without writing them.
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

        #pdo_source_impl

        #sdo_source_impl

        #[doc = #alias_doc]
        #vis type #node_alias = canopen_core::node::Node<#name, #tc, #rc, #sdo_count>;
    }
}

fn gen_pdo_meta(index: u16, subindex: u8, dt: &str, access: &str, entry_name: &str) -> TokenStream {
    let dt_ident = format_ident!("{}", dt);
    let access_ident = format_ident!("{}", access);
    quote! {
        canopen_core::od::OdEntryMeta {
            index: #index,
            subindex: #subindex,
            data_type: canopen_core::datatypes::DataType::#dt_ident,
            access: canopen_core::od::AccessType::#access_ident,
            pdo_mappable: false,
            name: #entry_name,
            max_size: None,
        }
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
