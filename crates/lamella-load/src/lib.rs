#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

//! Loads an ECMA-335 assembly into a runnable [`lamella_cil_runtime`] module.

extern crate alloc;

#[cfg(all(feature = "corlib-lazy", not(feature = "flash-image")))]
compile_error!(
    "corlib_resolution=lazy needs a FLASH-RESIDENT corlib: enable `flash-image` (which `corlib-lazy` \
     forwards) -- resolving out of a RAM-resident corlib costs more than the eager tier it replaces"
);

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use lamella_cil::{Opcode, Operand};
#[cfg(feature = "exceptions")]
use lamella_cil::EhKind;
use lamella_metadata::{
    Assembly, AttrArg, AttrElement, ConstantValue, Method, MethodSig, SigType, TargetLayout, TypeDef,
    TypeLayout, TypeName, decode_custom_attribute, layout_declared_value_type, layout_value_type,
};
use lamella_token::Token;

/// Pair an intrinsic fn with its stable registry id (FNV-1a-32 of the fn's own name, computed at
/// compile time) so binding carries the id the bake needs -- NO fn-pointer comparison, which is
/// unreliable on wasm32. Invoke with the BARE fn name that matches the registry (so `stringify!`
/// yields that name; a qualified path would hash wrong).
macro_rules! intrinsic {
    ($f:ident) => {
        (
            $f as lamella_cil_runtime::module::IntrinsicFn,
            lamella_cil_runtime::intrinsic_registry::intrinsic_id(stringify!($f)),
        )
    };
}
use lamella_cil_runtime::intrinsics::array_element_type;
use lamella_cil_runtime::intrinsics::{
    app_domain_friendly_name,
    array_can_write_as, array_clear_range, array_clone, array_clone_range, array_copy_range,
    array_create_instance, array_empty, array_get_value, array_rank, array_set_value,
    boolean_to_string,
    buffer_block_copy, buffer_byte_length, char_to_string, console_write,
    decimal_add, decimal_compare, decimal_divide, decimal_multiply, decimal_remainder,
    decimal_subtract,
    console_write_bool, console_write_char, console_write_int32, console_write_int64,
    console_write_uint32, console_write_uint64,
    console_set_new_line, console_write_line, console_write_line_bool, console_write_line_char, console_write_line_empty,
    console_write_line_int32, console_write_line_int64, console_write_line_object,
    console_write_line_uint32, console_write_line_uint64, debug_write,
    clock_is_set, clock_monotonic_millis, clock_set_ticks, clock_wall_changed,
    datetime_now_ticks, delegate_clone, delegate_combine, delegate_copy_entries, delegate_entries, delegate_equals,
    delegate_equals_object, delegate_get_hash_code, delegate_not_equals, delegate_remove, delegate_target,
    environment_exit, environment_get_command_line, environment_get_command_line_args,
    environment_get_entries, environment_get_os_version, environment_get_variable, environment_has_provider,
    environment_processor_count, environment_temp_path, environment_tick_count, environment_uses_line_feed,
    enum_format, enum_get_name,
    enum_get_names, enum_get_values, enum_has_flag, enum_is_defined, enum_parse,
    enum_to_object_core, enum_to_string_format, exception_ctor,
    exception_get_message, exception_runtime_inner_exception, exception_runtime_message,
    int32_to_string, int64_to_string,
    interlocked_compare_exchange,
    md_array_address, md_array_get,
    md_array_get_length, md_array_length, md_array_set, object_ctor, object_get_type,
    object_get_hash_code, object_memberwise_clone, object_reference_equals, object_to_string,
    initialize_array, get_custom_attributes, string_concat, string_concat_object2,
    string_ctor_char_array, string_ctor_char_array_range, string_ctor_char_ptr,
    string_ctor_char_ptr_range, string_ctor_char_repeat, string_get_pinnable_reference,
    runtime_helpers_offset_to_string_data,
    string_concat_object3, string_concat3,
    string_equals, string_get_chars, string_get_length, string_is_null_or_empty,
    string_intern, string_is_interned,
    string_create_from_chars, string_not_equals, string_substring, string_substring_len,
    type_from_handle, type_get_name,
    thread_start, thread_current, thread_finished, thread_join, thread_join_timeout, thread_yield, thread_sleep,
    monitor_enter, monitor_exit, monitor_is_entered,
    monitor_try_enter, monitor_try_enter_timeout, monitor_wait, monitor_wait_timeout,
    monitor_wait_timed_out, monitor_pulse,
    monitor_pulse_all,
    socket_connect_start, socket_connect_poll, socket_listen, socket_accept,
    socket_send, socket_recv, socket_set_recv_timeout, socket_local_port, socket_close,
    socket_udp_bind, socket_udp_send_to, socket_udp_recv_from, socket_udp_max_datagram,
    dns_resolve_host,
    net_is_available, net_iface_count, net_iface_oper_status, net_iface_type, net_iface_ipv4,
    net_iface_subnet, net_iface_gateway, net_iface_flags, net_change_count,
    tls_client_config, tls_client_config_identity, tls_check_identity, tls_peer_alert,
    tls_server_config, tls_client_new, tls_server_new, tls_process,
    tls_wants_write, tls_write_tls, tls_read_tls, tls_read_plain, tls_write_plain, tls_peer_cert,
    tls_session_flags, tls_close_notify, tls_close, tls_default_stack, tls_client_config_alpn, tls_alpn_is,
    tls_exporter_key, tls_drop_key, aead_siv_encrypt, aead_siv_decrypt, aead_import_key,
    fs_open, fs_read, fs_write, fs_seek, fs_length, fs_set_length, fs_flush, fs_close,
    fs_file_exists, fs_dir_exists, fs_delete_file, fs_create_dir, fs_delete_dir, fs_move, fs_list,
    drive_names, drive_kind, drive_total_size, drive_format, drive_filesystems, drive_mount_removable,
    storage_mount_ram, storage_mount_sd_over_spi, storage_mount_sd_over_spi_bus, storage_unmount,
    storage_is_mounted,
    serial_open, serial_read, serial_write, serial_bytes_to_read, serial_bytes_to_write,
    serial_flush, serial_discard_in, serial_discard_out, serial_close,
    marshal_alloc_hglobal, marshal_free_hglobal, marshal_read_byte, marshal_read_int16,
    marshal_read_int32, marshal_read_int64, marshal_write_byte, marshal_write_int16,
    marshal_write_int32, marshal_write_int64, marshal_size_of,
    intptr_from_raw_value, intptr_size, intptr_to_raw_value,
    mmio_read32, mmio_write32, mmio_read8, mmio_write8, mmio_read16, mmio_write16, pin_callback_thread,
    value_type_equals, value_type_field_at, value_type_get_hash_code, vector_type,
};
#[cfg(feature = "board-buses")]
use lamella_cil_runtime::intrinsics::{board_buses_length, board_buses_word};
#[cfg(feature = "wifi")]
use lamella_cil_runtime::intrinsics::{
    wifi_disconnect, wifi_join_start, wifi_join_stored, wifi_radio, wifi_record_clear,
    wifi_record_read, wifi_record_set_boot, wifi_record_write, wifi_state,
};
#[cfg(feature = "exceptions")]
use lamella_cil_runtime::intrinsics::type_initialization_exception_runtime_type_name;
#[cfg(feature = "gc")]
use lamella_cil_runtime::intrinsics::{gc_collect, weak_make_cell, weak_read_cell, weak_write_cell};
#[cfg(feature = "varargs")]
use lamella_cil_runtime::intrinsics::{arg_iterator_cookie, arg_iterator_get, arg_iterator_remaining};
#[cfg(feature = "finalizers")]
use lamella_cil_runtime::intrinsics::{
    reregister_finalize, suppress_finalize, wait_for_pending_finalizers,
};
use lamella_cil_runtime::intrinsics::{
    reflect_handle_equals, reflect_handle_not_equals, type_get_array_rank, type_get_base_type, type_get_element_type,
    type_contains_generic_parameters, type_get_full_name, type_is_array, type_is_assignable_from,
    type_is_class, type_is_enum, type_is_generic_type, type_is_generic_type_definition,
    type_is_interface, type_is_pointer, type_is_value_type,
};
#[cfg(feature = "reflection")]
use lamella_cil_runtime::intrinsics::{
    activator_create_instance, app_domain_assemblies, assembly_entry_point, assembly_full_name,
    assembly_get_type, assembly_get_types,
    constructor_invoke, field_get_raw_constant, field_get_value, field_is_literal,
    field_is_static, field_set_value, member_declaring_type, member_get_type, method_invoke, method_is_abstract,
    method_is_final, method_is_open, method_is_public, method_is_static, method_is_virtual, METHOD_IS_OPEN,
    method_parameter_count, method_parameter_custom_attributes, method_parameter_name,
    method_signature_type_name, METHOD_IS_VARARG,
    method_first_misfit, method_parameter_type, method_parameters_are, type_get_accessors, type_get_assembly,
    type_get_constructor, type_get_field, type_get_fields,
    type_get_method, type_get_methods, type_get_namespace,
    type_get_property, type_is_abstract, type_is_not_public, type_is_public,
    get_custom_attributes_of_type, is_custom_attribute_defined, method_get_parameter_row,
    type_get_event_row, type_get_property_row, module_get_assembly, type_get_module,
};
#[cfg(feature = "text")]
use lamella_cil_runtime::intrinsics::{
    char_is_digit, char_is_letter, char_is_letter_or_digit, char_is_lower, char_is_upper,
    char_is_white_space, char_to_lower, char_to_upper, string_contains, string_ends_with,
    string_index_of_char, string_index_of_string, string_insert, string_join,
    string_last_index_of_char, string_pad_left, string_pad_right, string_remove,
    string_replace_char, string_replace_string, string_split_char, string_starts_with,
    string_to_char_array, string_to_lower, string_to_upper, string_trim,
};
#[cfg(feature = "collections")]
use lamella_cil_runtime::intrinsics::{
    collection_contains, collection_push, list_add, list_clear, list_get_count, list_get_item,
    list_insert, list_remove_at, list_set_item, map_add, map_contains, map_get_count,
    map_get_item, map_remove, map_set_item, queue_dequeue, queue_peek, stack_peek, stack_pop,
};
#[cfg(feature = "NETMFv4_4")]
use lamella_cil_runtime::intrinsics::{
    boolean_parse, convert_to_boolean_int, convert_to_byte_int, convert_to_char_int,
    int32_parse, int64_parse, math_abs_int32, math_abs_int64, math_max_int32, math_max_int64,
    math_min_int32, math_min_int64, math_sign_int32, math_sign_int64,
};
#[cfg(feature = "reflection")]
use lamella_cil_runtime::intrinsics::type_property_custom_attributes;
#[cfg(feature = "reflection")]
use lamella_cil_runtime::intrinsics::type_event_custom_attributes;
#[cfg(feature = "float")]
use lamella_cil_runtime::intrinsics::{
    console_write_double, console_write_line_double, console_write_line_single, console_write_single,
    decimal_from_double, decimal_to_double, double_parse, double_to_exponential, double_to_fixed,
    double_to_string, single_parse, single_to_exponential, single_to_fixed, single_to_string,
};
#[cfg(feature = "float")]
use lamella_cil_runtime::intrinsics::{
    bitconverter_double_to_int64_bits, bitconverter_int32_bits_to_single,
    bitconverter_int64_bits_to_double, bitconverter_single_to_int32_bits, math_abs_f64,
    math_ceiling_f64, math_floor_f64, math_max_f64, math_min_f64, math_round_f64,
    math_truncate_f64,
};
#[cfg(all(feature = "NETMFv4_4", feature = "float"))]
use lamella_cil_runtime::intrinsics::convert_to_int32_double;
#[cfg(feature = "math-transcendental")]
use lamella_cil_runtime::intrinsics::{
    math_acos_f64, math_asin_f64, math_atan2_f64, math_atan_f64, math_cos_f64, math_cosh_f64,
    math_exp_f64, math_ieee_remainder_f64, math_log10_f64, math_log_base_f64, math_log_f64,
    math_pow_f64, math_sin_f64, math_sinh_f64, math_sqrt_f64, math_tan_f64, math_tanh_f64,
};
use lamella_cil_runtime::intrinsic_registry::MemberLookups;
#[cfg(feature = "runtime-async")]
use lamella_cil_runtime::intrinsics::{async_resume, async_suspend};
use lamella_cil_runtime::module::{
    AttrValue, BoxedPrimitive, IntrinsicType, LoadedAttribute, NamedMember, RawCil, SlotKind, VarargSite, asm_key,
};
#[cfg(feature = "reflection")]
use lamella_cil_runtime::module::{
    MethodParam, ReflectField, ReflectMethod, ReflectType, param_attr_key,
};
use lamella_cil_runtime::{
    CastElem, CastPrim, IntrinsicFn, MethodId, Module, PInvokeParam, PInvokeReturn, PInvokeTarget,
    PrimKind, TypeId, Value,
};

#[cfg(feature = "reflection")]
mod attribute_types;
pub mod monomorphize;
mod runtime_async;
mod settle;
mod variance;
#[cfg(feature = "generics")]
mod zeros;
#[cfg(feature = "reflection")]
mod reflected_library;
#[cfg(feature = "reflection")]
mod typeof_uses;
#[cfg(feature = "reflection")]
use reflected_library::{LibraryRows, ReflectedLibrary, materialize_reflected, record_reflected};
#[cfg(feature = "reflection")]
use typeof_uses::typeof_can_ask;

#[cfg(test)]
mod interface_override_tests;
#[cfg(test)]
mod array_shape_tests;
#[cfg(test)]
mod array_address_tests;
#[cfg(test)]
mod constructed_monitor_tests;
#[cfg(test)]
mod reflected_array_tests;
#[cfg(test)]
mod nested_array_base_tests;
#[cfg(test)]
mod type_operand_ownership_tests;
#[cfg(test)]
mod array_base_scope_tests;
#[cfg(test)]
mod fixed_string_tests;

#[cfg(test)]
mod slot_kind_tests;
#[cfg(test)]
mod stack_struct_tests;
#[cfg(test)]
mod external_cctor_tests;
#[cfg(test)]
mod constructor_binding_tests;
#[cfg(all(test, feature = "generics"))]
mod external_cctor_paths_tests;
#[cfg(all(test, feature = "reflection"))]
mod event_attribute_tests;

const TYPE_REF: u8 = 0x01;
const TYPE_DEF: u8 = 0x02;
const FIELD: u8 = 0x04;
const METHOD_DEF: u8 = 0x06;
const MEMBER_REF: u8 = 0x0A;
const TYPE_SPEC: u8 = 0x1B;
const ASSEMBLY_REF: u8 = 0x23;
const METHOD_SPEC: u8 = 0x2B;

const METHOD_VIRTUAL: u32 = 0x0040;
const METHOD_NEWSLOT: u32 = 0x0100;

/// A loaded program: the runnable module and the entry-point method to start at.
pub struct Program {
    /// The module holding every loaded method, with tokens and strings bound.
    pub module: Module,
    /// The `MethodId` of the assembly's entry point.
    pub entry: MethodId,
}

/// Why [`load`] could not produce a runnable program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    /// The assembly declares no entry point (CLI header EntryPointToken is 0).
    NoEntryPoint,
    /// The entry-point token names no method that has an IL body.
    EntryHasNoBody,
    /// The library assemblies reference each other in a cycle, so no load order can put every
    /// library after the ones it references.
    ///
    /// Reported rather than worked around: the loader binds each assembly's references against the
    /// names loaded so far, so one member of a cycle always loads before a name it needs. Refusing
    /// is the honest answer -- the alternative is an image where some of those calls silently
    /// resolve to nothing.
    CircularLibraryReferences,
    /// An assembly demands that its consumer understand something this runtime does not implement --
    /// a required custom modifier (ECMA-335 II.7.1.1) or a `CompilerFeatureRequiredAttribute`.
    ///
    /// **This is the mechanism .NET gives an assembly's author to make a future feature fail LOUDLY
    /// on an old consumer instead of running wrong on one, and refusing here is what honors it.**
    /// The message names the mechanism, the demanded name and the member carrying it, because a
    /// consumer that cannot say why it refused sends its reader to the wrong question.
    UnmetDemand(alloc::string::String),
    /// Two assemblies of the set declare one type name where this loader cannot tell which is meant:
    /// another assembly refers to the name, or the type is an exception, which a `catch` matches by
    /// name. The message names the type and the assemblies, and says what to do.
    SameNamedTypes(alloc::string::String),
    /// A marked method or a suspension helper violates the runtime async contract.
    InvalidAsync(String),
}

impl fmt::Display for LoadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            LoadError::NoEntryPoint => "assembly has no entry point",
            LoadError::EntryHasNoBody => "entry point has no IL body",
            LoadError::UnmetDemand(message) | LoadError::SameNamedTypes(message) | LoadError::InvalidAsync(message) => {
                return formatter.write_str(message);
            }
            LoadError::CircularLibraryReferences => {
                "the library assemblies reference each other in a cycle, so no order loads each \
                 one after the libraries it references"
            }
        })
    }
}

/// A name index mapping a stable encoding of a method's identity -- namespace, declaring
/// type, method name, and parameter types -- to its [`MethodId`]. Built while loading an
/// assembly, it lets a later assembly resolve a cross-assembly call to the defining
/// assembly's method by name (the metadata `MemberRef` carries the name, not a `MethodId`).
pub type NameIndex = BTreeMap<String, MethodId>;

/// A type index mapping a type's qualified name (`namespace.name`) to its global
/// [`crate::TypeId`]. Built while loading each assembly, it lets a cross-assembly interface
/// reference -- a `TypeRef` an implementing type names (e.g. a program class implementing
/// `[corlib]System.IComparable`) -- resolve to the defining assembly's `TypeId` by name.
pub type TypeNameIndex = BTreeMap<String, TypeId>;

/// A static-field index mapping a field's qualified name (`namespace.type.field`) to the
/// module storage slot [`Module::bind_static_field`] assigned it. Built while loading each
/// assembly (the corlib first), it lets a cross-assembly `ldsfld`/`stsfld` -- a `MemberRef`
/// a program names (e.g. `[corlib]System.BitConverter::IsLittleEndian`) -- resolve to the
/// defining assembly's storage slot by name, so the program's token and the corlib's own
/// `FieldDef` token share one slot (the corlib `.cctor` writes it, the program reads it).
/// Mirrors [`TypeNameIndex`], keyed by `namespace.type.field` instead of `namespace.type`.
/// Cross-assembly field resolution by qualified name, for BOTH storage kinds.
///
/// A program's `MemberRef` to another assembly's field carries the program's own token, which the
/// declaring assembly never bound -- so the two are matched by NAME, exactly as methods are. Statics
/// and instance fields need separate maps because their slots mean different things (a static
/// storage cell versus an offset within an instance) and a single map would let one answer for the
/// other.
#[derive(Default)]
struct FieldNameIndex {
    /// Qualified name -> static storage slot.
    statics: BTreeMap<String, usize>,
    /// Qualified name -> instance-field slot within its declaring type's layout.
    instances: BTreeMap<String, u32>,
    /// Qualified ENUM type name -> the zero its storage takes, which is its UNDERLYING type's zero
    /// and not a null reference (ECMA-335 II.14.3: an enum IS its underlying integral type).
    ///
    /// It rides here because it answers a question about fields -- what one of this type holds
    /// before anything assigns it -- and because it has to cross assemblies for the same reason the
    /// slot maps do: a program's field can be typed with the corlib's enum, and the reference
    /// carries a name rather than anything the declaring assembly bound. Each assembly indexes its
    /// own enums before its fields are laid out, so a type declared later in the same assembly is
    /// still known when a field names it.
    enum_zeros: BTreeMap<String, Value>,
}

impl FieldNameIndex {
    fn new() -> FieldNameIndex {
        FieldNameIndex::default()
    }
}

/// The qualified key (`namespace.name`) for a type, matching across assemblies: a program's
/// `TypeRef` to a corlib interface computes the same key the corlib's `TypeDef` did.
fn type_name_key(name: TypeName<'_>) -> String {
    type_key(name.namespace, name.name)
}

/// The key the type index holds for the type `token` names -- a `TypeDef` or a `TypeRef` -- spelled
/// as [`key_type_name`] spelled it when the type was indexed: a NESTED type's enclosing chain where
/// its namespace would be. A token's own row names a nested type with an empty namespace, so
/// [`type_name_key`] over it looks up a key nothing was indexed under, or another type's.
fn type_index_key(assembly: &Assembly, token: Token) -> Option<String> {
    let (namespace, name) = assembly.type_token_full_name(token)?;
    Some(type_key(&namespace, &name))
}

/// [`type_name_key`] over an already-resolved pair, which is the form
/// [`Assembly::type_token_full_name`] answers in: a NESTED type's key carries its enclosing chain
/// where its namespace would be, and that chain is an owned `String` rather than a borrow of the
/// row. One formatter for both, so a nested key and a top-level one cannot drift apart.
fn type_key(namespace: &str, name: &str) -> String {
    alloc::format!("{namespace}.{name}")
}

/// A type's canonical FULL name -- `namespace.name`, or the BARE `name` in the global namespace
/// (no leading `.`). This is the form the exception TAG model hashes
/// (`lamella_metadata::exception_tag_for_name` omits the `.` when the namespace is empty), so a
/// type's recorded full-name tag agrees with the tag a `catch` of it computes from the same name.
/// Distinct from [`type_name_key`], which always prefixes the `.` for its self-consistent index.
fn full_type_name(name: TypeName<'_>) -> String {
    if name.namespace.is_empty() {
        name.name.into()
    } else {
        alloc::format!("{}.{}", name.namespace, name.name)
    }
}

/// The `(namespace, name)` a CROSS-ASSEMBLY reference to `type_def` arrives under.
///
/// For an ordinary type this is just its own pair. For a NESTED type it is not: a nested
/// `TypeDef`'s metadata namespace is EMPTY, because its enclosing type lives in `NestedClass`
/// (II.22.32) rather than in its name. Keying one by that empty namespace makes every same-named
/// nested type in the assembly share a key -- `Widget.Nested` and `Gadget.Nested` both reduce to
/// `.Nested` -- so the index silently keeps whichever was walked last.
///
/// A reference to a nested type arrives carrying the enclosing chain, so the enclosing type's FULL
/// name stands in for the namespace here. `Widget.Nested` keys as `Lamella.Checks.Widget` +
/// `Nested`, which both MATCHES the incoming reference and separates the two -- the collision is
/// answered by construction rather than by a rule anyone has to remember.
///
/// The walk is bounded: a malformed cyclic `NestedClass` cannot spin here.
/// It DELEGATES, and that is the point of it now. This walk existed here and again in the binder,
/// and the `TypeRef` half -- which a reference to a nested type needs and a definition never does --
/// existed in neither. One function in `lamella-metadata` answers for both tables, so the index this
/// builds from a `TypeDef` and the lookup another assembly makes through a `TypeRef` cannot spell
/// the same type two ways.
fn key_type_name(assembly: &Assembly<'_>, type_def: &TypeDef<'_>) -> Option<(String, String)> {
    assembly.type_token_full_name(type_def.token())
}

/// The corlib field a managed `System.Exception` constructor stores its message in, in the
/// qualified form both loaders key an instance field by.
///
/// The runtime reads this one field itself, to report an exception that escaped with the message
/// the program gave it, so its slot is recorded as the layout is decided -- see
/// [`lamella_cil_runtime::Module::bind_exception_message_slot`] for why by name would not do.
const EXCEPTION_MESSAGE_FIELD: &str = "System.Exception._message";

/// The corlib fields a managed `System.Threading.Thread` keeps the scheduler's id for its thread and
/// its `Name` in, in the same qualified form. A debugger reads them to show a thread by the name its
/// program gave it, so their slots are recorded as [`EXCEPTION_MESSAGE_FIELD`]'s is.
const THREAD_ID_FIELD: &str = "System.Threading.Thread._id";
const THREAD_NAME_FIELD: &str = "System.Threading.Thread._name";
/// The one it keeps its `IsBackground` in, which the scheduler reads.
const THREAD_BACKGROUND_FIELD: &str = "System.Threading.Thread._isBackground";

/// Records the slot of an instance field the RUNTIME reads by itself, where `key` names one.
fn bind_runtime_field(module: &mut Module, key: &str, slot: u32) {
    match key {
        EXCEPTION_MESSAGE_FIELD => module.bind_exception_message_slot(slot),
        THREAD_ID_FIELD => module.bind_thread_id_slot(slot),
        THREAD_NAME_FIELD => module.bind_thread_name_slot(slot),
        THREAD_BACKGROUND_FIELD => module.bind_thread_background_slot(slot),
        _ => {}
    }
}

/// [`field_name_key`] over an already-resolved `(namespace, type)` pair -- the form
/// [`key_type_name`] produces for a nested type, whose namespace is not its own.
fn field_key(namespace: &str, type_name: &str, field: &str) -> String {
    alloc::format!("{namespace}.{type_name}.{field}")
}

/// The qualified key (`namespace.type.field`) for a static field, matching across assemblies:
/// a program's `ldsfld`/`stsfld` `MemberRef` (whose parent `TypeRef` gives the declaring type's
/// name, and whose member name gives the field name) computes the same key the corlib's own
/// `FieldDef` did. Keys [`FieldNameIndex`].
fn field_name_key(declaring: TypeName<'_>, field: &str) -> String {
    alloc::format!("{}.{}.{}", declaring.namespace, declaring.name, field)
}

/// Whether a type may declare several methods named `method` that differ in what they return alone. In C# those are
/// the conversion operators: `op_Implicit` and `op_Explicit` (ECMA-335 6th ed I.10.2, CLS Rule 38), and from C# 11
/// the checked one (Microsoft's C# 11 specification, Checked user-defined operators).
pub(crate) fn differs_by_result(method: &str) -> bool {
    matches!(method, "op_Implicit" | "op_Explicit" | "op_CheckedExplicit")
}

/// A stable key for a method's identity across assemblies: its namespace, declaring type
/// name, method name, the number of its type parameters, parameter types, and for a conversion operator what
/// it converts to ([`differs_by_result`]). A program's `MemberRef` to a corlib method computes the same key the
/// corlib's `MethodDef` did, so they match (ECMA-335 6th ed II.22.25).
///
/// A class may declare `M(int)` beside `M<T>(int)`, so the number of type parameters belongs to the
/// key (ECMA-335 6th ed II.9.8), spelled as [`sig_encode`] spells it. A method without any keeps the
/// key it always had.
///
/// Each parameter is encoded by [`encode_sig_type`] against `assembly`, which resolves a
/// `Class` / `ValueType` token to the named type -- a `Class(token)` carries a metadata
/// token that differs between assemblies (the program's `TypeRef` vs the corlib's
/// `TypeDef` for the same type), so the raw `{:?}` would not match across the seam.
fn name_key(
    assembly: &Assembly,
    namespace: &str,
    type_name: &str,
    method: &str,
    generic_arity: u32,
    params: &[SigType],
    return_type: Option<&SigType>,
) -> String {
    let mut key = match generic_arity {
        0 => alloc::format!("{namespace}.{type_name}.{method}|"),
        arity => alloc::format!("{namespace}.{type_name}.{method}`{arity}|"),
    };
    for param in params {
        key.push_str(&encode_sig_type(assembly, param));
        key.push(',');
    }
    if differs_by_result(method) {
        if let Some(ret) = return_type {
            key.push_str("->");
            key.push_str(&encode_sig_type(assembly, ret));
        }
    }
    key
}

/// A portable encoding of one parameter [`SigType`]: a token-bearing `Class` / `ValueType`
/// (or an array / pointer / byref of one) resolves to the named type so the encoding is the
/// same across assemblies; every token-free type keeps its stable `{:?}` form (so a
/// primitive-only signature, like `Concat(string, string)`, encodes exactly as before).
///
/// A type is named by the name that identifies it, [`Assembly::type_token_full_name`]: a nested
/// type's own row has an empty namespace and its enclosing type is in another table (ECMA-335 6th
/// ed II.22.32 for a `TypeDef`, II.22.38 for a `TypeRef`), so two nested types of one simple name
/// under different enclosing types are two names, and a nested type reached by a `TypeRef` from
/// another assembly is named as its `TypeDef` is. A multi-dimensional array is its element type,
/// encoded the same way, and its rank (II.23.2.13).
pub(crate) fn encode_sig_type(assembly: &Assembly, sig: &SigType) -> String {
    match sig {
        SigType::Class(token) | SigType::ValueType(token) => match assembly.type_token_full_name(*token) {
            Some((namespace, name)) => match canonical_sig_type(&namespace, &name) {
                Some(canonical) => alloc::format!("{canonical:?}"),
                None => {
                    let kind = if matches!(sig, SigType::Class(_)) {
                        "Class"
                    } else {
                        "ValueType"
                    };
                    alloc::format!("{kind}({namespace}.{name})")
                }
            },
            None => alloc::format!("{sig:?}"),
        },
        SigType::SzArray(element) => {
            alloc::format!("SzArray({})", encode_sig_type(assembly, element))
        }
        SigType::Array { element, rank } => {
            alloc::format!("Array({},{rank})", encode_sig_type(assembly, element))
        }
        SigType::Pointer(pointee) => {
            alloc::format!("Pointer({})", encode_sig_type(assembly, pointee))
        }
        SigType::ByRef(referent) => {
            alloc::format!("ByRef({})", encode_sig_type(assembly, referent))
        }
        SigType::GenericInst {
            definition,
            arguments,
        } => {
            let mut key = alloc::format!("GenericInst({}", encode_sig_type(assembly, definition));
            for argument in arguments {
                key.push(',');
                key.push_str(&encode_sig_type(assembly, argument));
            }
            key.push(')');
            key
        }
        other => alloc::format!("{other:?}"),
    }
}

/// The `ELEMENT_TYPE_*` short form a fully-named core `System` type maps to, so a `Class` /
/// `ValueType` reference to it (e.g. a corlib's own `System.Object`, or a `[mscorlib]` ref csc
/// emits) encodes the same as the short form a program uses for the same type.
fn canonical_sig_type(namespace: &str, name: &str) -> Option<SigType> {
    if namespace != "System" {
        return None;
    }
    Some(match name {
        "Object" => SigType::Object,
        "String" => SigType::String,
        "Void" => SigType::Void,
        "Boolean" => SigType::Boolean,
        "Char" => SigType::Char,
        "SByte" => SigType::I1,
        "Byte" => SigType::U1,
        "Int16" => SigType::I2,
        "UInt16" => SigType::U2,
        "Int32" => SigType::I4,
        "UInt32" => SigType::U4,
        "Int64" => SigType::I8,
        "UInt64" => SigType::U8,
        "Single" => SigType::R4,
        "Double" => SigType::R8,
        "IntPtr" => SigType::IntPtr,
        "UIntPtr" => SigType::UIntPtr,
        _ => return None,
    })
}

/// The assembly a RESIDENT load entry point reads from -- one whose PE outlives the [`Module`] built
/// from it, so method CIL can be borrowed in place. By default any borrow will do, but under
/// `flash-image` (XIP) the bytes must be `'static` -- borrowed straight from the flash-resident image
/// (device flash ROM, or a host `Box::leak`) so the raw CIL is never copied into RAM (see [`RawCil`]).
/// Baking the `'static` into this one alias keeps the resident signatures uniform across both builds;
/// only this definition changes, so a non-XIP build is byte-identical and `'pe` simply goes unused
/// under XIP.
///
/// A load whose PE does NOT outlive the module -- a REPL delta or bootstrap arriving over the wire --
/// takes a plain [`Assembly`] and a copying [`CilMaterializer`] instead, which is what lets those
/// bytes be freed after the load. See [`load_delta`].
#[cfg(not(feature = "flash-image"))]
pub type SourceAssembly<'pe> = Assembly<'pe>;
/// The `flash-image` (XIP) form: the PE bytes are `'static` so method CIL can be borrowed from flash.
/// See the default form above for the full rationale.
#[cfg(feature = "flash-image")]
pub type SourceAssembly<'pe> = Assembly<'static>;

/// PE bytes a HOST caller can hand to a resident load entry point, whatever this build's
/// [`SourceAssembly`] demands: the borrow unchanged by default, and a leaked `'static` copy under
/// `flash-image`, which is the "or a host `Box::leak`" the alias above describes.
///
/// # Why this lives here rather than at the call site
///
/// A crate cannot see its dependencies' features, so a caller wanting to know whether THIS crate
/// was built with `flash-image` can only enumerate the features it believes forward it -- and that
/// enumeration is a list that goes stale silently every time a new path reaches the same condition.
/// `lamella-runner` carried exactly such a list, widened once already, and a third path
/// (`lamella-wasm`'s baker, which selects `code-in-place` on this crate DIRECTLY rather than through
/// the runner) then reached `flash-image` without being named. The failure was a build error rather
/// than a wrong answer, which is the good half; the bad half is that it fired only on a
/// COMBINATION, so every one-feature-at-a-time gate stayed green over it.
///
/// Asking the question in the crate whose feature it is makes the answer structural: Cargo unifies
/// `flash-image` across the whole build, so a path nobody has thought of yet gets the right form
/// without anybody widening a list.
///
#[cfg(not(feature = "flash-image"))]
#[must_use]
pub fn resident_bytes(bytes: &[u8]) -> &[u8] {
    bytes
}

/// The `flash-image` form of [`resident_bytes`]: a leaked `'static` copy, because a resident load
/// borrows method CIL out of these bytes for the lifetime of the [`Module`].
#[cfg(feature = "flash-image")]
#[must_use]
pub fn resident_bytes(bytes: &[u8]) -> &'static [u8] {
    alloc::boxed::Box::leak(bytes.to_vec().into_boxed_slice())
}

/// Decides where one method's raw CIL LIVES, for a load reading a PE that is valid for `'pe`.
///
/// Residence is a property of the VALUE, not of the build ([`RawCil`]), so it cannot be settled by a
/// `cfg` -- one `flash-image` binary loads flash-resident assemblies AND wire-delivered deltas in the
/// same session. Threading the decision as a function tied to the PE's own lifetime puts the choice
/// where the evidence is: [`flash_cil`] only type-checks where `'pe` is genuinely `'static`, because a
/// `fn(&'static [u8]) -> RawCil` cannot be passed where a `fn(&'pe [u8]) -> RawCil` is wanted for a
/// shorter `'pe`. The compiler, not a comment, is what stops a borrow of freed delta bytes.
pub type CilMaterializer<'pe> = fn(&'pe [u8]) -> RawCil;

/// Materializes one method's raw CIL for [`Module::add_method`] by BORROWING the PE in place: an
/// owned `Box` copy by default (no XIP to borrow from), or -- under `flash-image` -- a zero-copy
/// `&'static` borrow of the flash-resident PE.
///
/// The `'static` on the XIP form is what makes this a FLASH residence: it is the proof that the PE
/// outlives the module, and it can only be supplied by a caller that genuinely holds flash-resident
/// bytes.
#[cfg(not(feature = "flash-image"))]
fn flash_cil(bytes: &[u8]) -> RawCil {
    bytes.to_vec().into_boxed_slice()
}
#[cfg(feature = "flash-image")]
fn flash_cil(bytes: &'static [u8]) -> RawCil {
    RawCil::Flash(bytes)
}

/// Materializes one method's raw CIL by COPYING it out of the PE, so the module owns its bodies and
/// the PE can be dropped the moment the load returns. Accepts a borrow of ANY lifetime -- that is the
/// whole point, and the reason a REPL submission need not leak its delta.
///
/// This is what the default (non-XIP) build has always done; under `flash-image` it is the [`RawCil`]
/// arm that keeps a RAM-delivered body out of the flash-borrow discipline.
#[cfg(not(feature = "flash-image"))]
fn ram_cil(bytes: &[u8]) -> RawCil {
    bytes.to_vec().into_boxed_slice()
}
#[cfg(feature = "flash-image")]
fn ram_cil(bytes: &[u8]) -> RawCil {
    RawCil::Ram(bytes.to_vec().into_boxed_slice())
}

/// The names a reference may spell although two assemblies declare them: the attributes a compiler
/// writes into an assembly whose target lacks them, and `IsExternalInit`, which a library declares so
/// that its `init` setters compile. A name that starts with `<` is never a reference's to spell.
const COMPILER_MARKERS: &[&str] = &[
    "Microsoft.CodeAnalysis.EmbeddedAttribute",
    "System.Runtime.CompilerServices.ExtensionMarkerAttribute",
    "System.Runtime.CompilerServices.IsExternalInit",
    "System.Runtime.CompilerServices.IsReadOnlyAttribute",
    "System.Runtime.CompilerServices.IsUnmanagedAttribute",
    "System.Runtime.CompilerServices.NativeIntegerAttribute",
    "System.Runtime.CompilerServices.NullableAttribute",
    "System.Runtime.CompilerServices.NullableContextAttribute",
    "System.Runtime.CompilerServices.ParamCollectionAttribute",
    "System.Runtime.CompilerServices.RefSafetyRulesAttribute",
    "System.Runtime.CompilerServices.RequiresLocationAttribute",
    "System.Runtime.CompilerServices.ScopedRefAttribute",
];

/// `names` as prose: `a` and `b`, or `a`, `b` and `c`.
fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => alloc::format!("`{only}`"),
        [head @ .., last] => {
            let head: Vec<String> = head.iter().map(|name| alloc::format!("`{name}`")).collect();
            alloc::format!("{} and `{last}`", head.join(", "))
        }
    }
}

/// Refuses a set of assemblies in which a type cannot be told from another of one name: two assemblies
/// declare the name, and either another assembly refers to it, or it is an exception type in both.
///
/// This loader finds a type another assembly refers to by its full name, and a `catch` matches an
/// exception by its full name, where .NET goes by the assembly as well. Anywhere else, two assemblies
/// may declare one name: each one's own uses are its own, and `Interop` in two libraries is ordinary.
/// The answer does not depend on the order the assemblies come in.
pub fn refuse_same_named_types(assemblies: &[&Assembly<'_>]) -> Result<(), LoadError> {
    let mut declared: BTreeMap<String, Vec<(usize, u32)>> = BTreeMap::new();
    let mut nested: BTreeMap<String, Vec<(usize, u32)>> = BTreeMap::new();
    for (position, assembly) in assemblies.iter().enumerate() {
        for type_def in assembly.type_defs() {
            if type_def.is_nested() {
                if let Some((chain, name)) = key_type_name(assembly, &type_def) {
                    nested.entry(type_key(&chain, &name)).or_default().push((position, type_def.token().row()));
                }
                continue;
            }
            let Some(name) = type_def.name() else {
                continue;
            };
            if name.name.starts_with('<') {
                continue;
            }
            declared.entry(full_type_name(name)).or_default().push((position, type_def.token().row()));
        }
    }
    declared.retain(|_, declarers| declarers.len() > 1);
    if declared.is_empty() {
        return Ok(());
    }
    nested.retain(|_, declarers| declarers.len() > 1);
    let name_of = |assembly: &Assembly<'_>| -> String {
        String::from(assembly.assembly_name().unwrap_or("an unnamed assembly"))
    };
    let names_of = |declarers: &[(usize, u32)]| -> Vec<String> {
        let names: BTreeSet<String> = declarers.iter().map(|(position, _)| name_of(assemblies[*position])).collect();
        names.into_iter().collect()
    };
    let mut referring: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for assembly in assemblies {
        for type_ref in assembly.type_refs() {
            if type_ref.resolution_scope().table() == TYPE_REF {
                continue;
            }
            let Some(name) = type_ref.name() else {
                continue;
            };
            let full = full_type_name(name);
            if declared.contains_key(&full) && !COMPILER_MARKERS.contains(&full.as_str()) {
                referring.entry(full).or_default().insert(name_of(assembly));
            }
        }
    }
    if let Some((full, referrers)) = referring.iter().next() {
        let referrers: Vec<String> = referrers.iter().cloned().collect();
        return Err(LoadError::SameNamedTypes(alloc::format!(
            "The type `{full}` is declared by {}, and {} {} to it. Lamella finds a type another \
             assembly refers to by its full name, so it cannot tell which one is meant. To run this \
             program, rename one of these types, move it to another namespace, or remove one of these \
             assemblies from the program.",
            listed(&names_of(&declared[full])),
            listed(&referrers),
            if referrers.len() == 1 { "refers" } else { "refer" },
        )));
    }
    for (full, declarers) in declared.iter().chain(nested.iter()) {
        let exceptions: Vec<(usize, u32)> = declarers
            .iter()
            .copied()
            .filter(|(position, row)| definition_is_exception(assemblies, *position, *row))
            .collect();
        if exceptions.len() > 1 {
            return Err(LoadError::SameNamedTypes(alloc::format!(
                "The exception type `{full}` is declared by {}. Lamella matches a catch clause by the \
                 exception type's full name, so a catch of one would also catch the other. To run this \
                 program, rename one of these types or move it to another namespace.",
                listed(&names_of(&exceptions)),
            )));
        }
    }
    Ok(())
}

/// Whether the type at `row` of `assemblies[assembly]` derives from `System.Exception`, read from metadata
/// alone: its chain may pass through a constructed base, and through other assemblies by name.
pub(crate) fn definition_is_exception(assemblies: &[&Assembly<'_>], assembly: usize, row: u32) -> bool {
    let mut at = assembly;
    let mut token = Token::new(TYPE_DEF, row);
    for _ in 0..64 {
        let current = assemblies[at];
        token = match token.table() {
            TYPE_DEF => {
                let Some(type_def) = current.type_def(token.row()) else {
                    return false;
                };
                if type_def.name().is_some_and(|name| name.namespace == "System" && name.name == "Exception") {
                    return true;
                }
                type_def.extends()
            }
            TYPE_REF => {
                let Some(name) = current.type_token_name(token) else {
                    return false;
                };
                if name.namespace == "System" && name.name == "Exception" {
                    return true;
                }
                let found = assemblies
                    .iter()
                    .enumerate()
                    .find_map(|(position, other)| other.find_type(name.namespace, name.name).map(|found| (position, found)));
                let Some((position, found)) = found else {
                    return false;
                };
                at = position;
                found.token()
            }
            TYPE_SPEC => match current.type_spec_signature(token) {
                Some(SigType::GenericInst { definition, .. }) => match definition.as_ref() {
                    SigType::Class(base) | SigType::ValueType(base) => *base,
                    _ => return false,
                },
                _ => return false,
            },
            _ => return false,
        };
    }
    false
}

/// Refuses an assembly whose author marked it "do not use this if you do not understand it" with
/// something this runtime does not implement.
///
/// The decision is `lamella_metadata::demands`, where signatures and custom attributes are read, so
/// the AOT backend -- which never goes through this loader -- asks the identical question of the
/// identical lists. This function is the loader's door, not a second copy of the rule.
///
/// Refusing at LOAD is deliberately earlier than either tier would otherwise fail: a compiled build
/// rejects unknown IL when it compiles, and an interpreted one traps at run time, on the device.
/// A demand is legible in the metadata before either happens, so both can be loud and early.
fn refuse_unmet_demands(assemblies: &[&Assembly<'_>]) -> Result<(), LoadError> {
    for assembly in assemblies {
        if let Some(message) = lamella_metadata::demands::unmet_demand(assembly) {
            return Err(LoadError::UnmetDemand(message));
        }
    }
    Ok(())
}

/// Builds a runnable [`Program`] from `assembly`.
///
/// Every method with a body is added and bound to its MethodDef token (methods
/// iterate in table order, so the running 1-based count is the row that, tagged
/// [`METHOD_DEF`], reconstructs the token: a token's top byte names the table and
/// its rows are numbered from one, ECMA-335 6th ed III.1.9). `ldstr` and
/// recognized BCL calls are then resolved. The entry point is found by matching the
/// CLI header's entry-point token (ECMA-335 6th ed II.25.3.3).
///
/// # Errors
/// [`LoadError::UnmetDemand`] if the assembly demands something this runtime does not
/// implement (a required custom modifier, ECMA-335 6th ed II.7.1.1, or a
/// `CompilerFeatureRequiredAttribute`, a .NET attribute that ECMA-335 6th ed's standard
/// libraries do not define: IV.5, whose CLILibraryTypes.xml names no such type),
/// [`LoadError::NoEntryPoint`] if the assembly names no entry point, or
/// [`LoadError::EntryHasNoBody`] if that token has no loadable body.
pub fn load<'pe>(assembly: &SourceAssembly<'pe>) -> Result<Program, LoadError> {
    runtime_async::check_all(None, &[assembly])?;
    refuse_unmet_demands(&[assembly])?;
    if assembly.image().entry_point_token() == 0 {
        return Err(LoadError::NoEntryPoint);
    }
    let mut module = Module::new();
    let mut index = NameIndex::new();
    let mut type_index = TypeNameIndex::new();
    let mut field_index = FieldNameIndex::new();
    let entry = load_assembly(
        &mut module,
        assembly,
        flash_cil,
        0,
        &mut index,
        &mut type_index,
        &mut field_index,
        false,
    );
    let entry = entry.ok_or(LoadError::EntryHasNoBody)?;
    settle_alone(&mut module, assembly);
    module.freeze();
    Ok(Program { module, entry })
}

/// Settles the calls of a module that holds `assembly` alone ([`settle::settle`]).
fn settle_alone(module: &mut Module, assembly: &Assembly<'_>) {
    let alone = [monomorphize::DefinitionSource { assembly: *assembly, asm: 0, type_offset: Some(0) }];
    let _ = settle::settle(module, &alone, &[], &[], None, None);
}

/// [`load`] WITHOUT the final freeze -- the bake pipeline's entry: the reachability trim
/// must scrub the still-mutable builders (so every frozen table and pool shrinks), and
/// [`Module::write_baked`] freezes afterwards. A module this returns is NOT ready to run.
///
/// # Errors
/// As [`load`].
pub fn load_unfrozen<'pe>(assembly: &SourceAssembly<'pe>) -> Result<Program, LoadError> {
    runtime_async::check_all(None, &[assembly])?;
    refuse_unmet_demands(&[assembly])?;
    if assembly.image().entry_point_token() == 0 {
        return Err(LoadError::NoEntryPoint);
    }
    let mut module = Module::new();
    let mut index = NameIndex::new();
    let mut type_index = TypeNameIndex::new();
    let mut field_index = FieldNameIndex::new();
    let entry = load_assembly(
        &mut module,
        assembly,
        flash_cil,
        0,
        &mut index,
        &mut type_index,
        &mut field_index,
        false,
    );
    let entry = entry.ok_or(LoadError::EntryHasNoBody)?;
    settle_alone(&mut module, assembly);
    Ok(Program { module, entry })
}

/// Loads an assembly that declares no entry point (a library) into a [`Module`], binding its
/// types + methods exactly as [`load`] does but WITHOUT requiring -- or running -- an entry point.
/// The REPL emits a `/target:library` session class and invokes a named method by id (never an
/// entry), so this lets it load that image directly instead of carrying an unused dummy `Main`.
///
/// A library loaded alone is lowered for what its own code names: every closed generic
/// instantiation it spells whose definition it declares -- a method taking a `Span<byte>`, where the
/// library is the corlib that declares `Span<T>` -- gets its own type identity, as it would beside a
/// program. One whose definition lives in an assembly this load was not given stays unlowered, and
/// its call sites keep the mark `Module::validate_profile` refuses by name.
pub fn load_library<'pe>(assembly: &SourceAssembly<'pe>) -> Result<Module, LoadError> {
    runtime_async::check_library(assembly)?;
    let mut module = Module::new();
    let mut index = NameIndex::new();
    let mut type_index = TypeNameIndex::new();
    let mut field_index = FieldNameIndex::new();
    let mut heirs: Vec<GenericBaseHeir<'_>> = Vec::new();
    let type_offset = module.type_count();
    let _ = load_assembly_collecting(
        &mut module,
        assembly,
        flash_cil,
        0,
        &mut index,
        &mut type_index,
        &mut field_index,
        false,
        &mut heirs,
        &[],
    );
    let sources = [monomorphize::DefinitionSource {
        assembly: assembly.clone(),
        asm: 0,
        type_offset: Some(type_offset),
    }];
    #[cfg_attr(not(feature = "generics"), allow(unused_mut))]
    let (mut constructed, mut sites) = (Vec::new(), Vec::new());
    #[cfg(feature = "generics")]
    {
        let plan = monomorphize::collect_instantiations(assembly, &[]);
        if !plan.is_empty() {
            let lowering = monomorphize::monomorphize(
                &mut module,
                &sources,
                &type_index,
                &field_index,
                flash_cil,
                &plan,
                &heirs,
                None,
            );
            relink_generic_base_heirs(&mut module, &heirs, &lowering);
            monomorphize::name_unlowered_sites(&mut module, &sources, &lowering);
            (constructed, sites) = (lowering.constructed, lowering.member_sites);
        }
    }
    #[cfg(not(feature = "generics"))]
    let _ = &heirs;
    let _ = settle::settle(&mut module, &sources, &constructed, &sites, None, None);
    #[cfg(feature = "generics")]
    zeros::fill(&mut module, &sources, &constructed);
    module.freeze();
    Ok(module)
}

/// Loads the incremental-REPL bootstrap library exactly as [`load_library`] does, but also
/// returns the name indices it built -- the method [`NameIndex`] and type [`TypeNameIndex`], each
/// keyed by qualified name. These seed a [`DeltaContext`] so a later submission delta (loaded
/// through [`load_delta`]) can resolve a cross-assembly reference into the bootstrap BY NAME -- a
/// declared type's base `System.Object::.ctor`, or the `<repl>.__Repl` the delta references. (The
/// static-field index is internal to one assembly's load and not needed across deltas.)
///
/// The bootstrap PE is the one the host emits over the wire, so it is NOT required to outlive the
/// module: its bodies are copied out ([`ram_cil`]) and the caller may drop the bytes on return.
#[must_use]
pub fn load_bootstrap<'pe>(assembly: &Assembly<'pe>) -> (Module, NameIndex, TypeNameIndex) {
    let mut module = Module::new();
    let mut index = NameIndex::new();
    let mut type_index = TypeNameIndex::new();
    let mut field_index = FieldNameIndex::new();
    let _ = load_assembly(
        &mut module,
        assembly,
        ram_cil,
        0,
        &mut index,
        &mut type_index,
        &mut field_index,
        false,
    );
    settle_alone(&mut module, assembly);
    module.freeze();
    (module, index, type_index)
}

/// Like [`load_bootstrap`], but loads a resident `corlib` beneath the bootstrap first, so the
/// returned name indices resolve the FULL managed BCL surface by name: a later submission delta's
/// cross-assembly `MemberRef` to a MANAGED corlib method (e.g. `System.String::IsNullOrEmpty` -- a
/// real IL body, not a `[RuntimeProvided]` intrinsic the [`bind_bcl_calls`] fallback recognizes)
/// binds to the corlib's [`MethodId`] instead of trapping. This is the EAGER corlib-resolution
/// tier: the whole corlib is resident in RAM (~1 MiB), which desktop / WASM / roomy MCUs afford; a
/// constrained tier resolves the same members lazily from a flash-resident corlib instead. corlib
/// takes asm 0 and the bootstrap asm 1, so submissions start at asm 2 ([`DeltaContext::new_at`]).
///
/// The last of the four results is the record of the closed generic types the library's own code names, made here
/// because any of its methods can run: give it to the session's context with [`DeltaContext::with_instantiations`], so
/// that a submission naming one of them gets the same type.
#[must_use]
pub fn load_bootstrap_with_corlib<'c, 'b>(
    corlib: &SourceAssembly<'c>,
    bootstrap: &Assembly<'b>,
) -> (Module, NameIndex, TypeNameIndex, monomorphize::SessionInstantiations) {
    let mut module = Module::new();
    #[cfg_attr(not(feature = "generics"), allow(unused_mut))]
    let mut instantiations = monomorphize::SessionInstantiations::default();
    let mut heirs: Vec<GenericBaseHeir<'_>> = Vec::new();
    let mut index = NameIndex::new();
    let mut type_index = TypeNameIndex::new();
    let mut field_index = FieldNameIndex::new();
    load_assembly_collecting(
        &mut module,
        corlib,
        flash_cil,
        LAZY_CORLIB_ASM,
        &mut index,
        &mut type_index,
        &mut field_index,
        true,
        &mut heirs,
        &[],
    );
    let bootstrap_offset = module.type_count();
    load_assembly(
        &mut module,
        bootstrap,
        ram_cil,
        1,
        &mut index,
        &mut type_index,
        &mut field_index,
        true,
    );
    let sources = [
        monomorphize::DefinitionSource { assembly: *bootstrap, asm: 1, type_offset: Some(bootstrap_offset) },
        monomorphize::DefinitionSource { assembly: *corlib, asm: LAZY_CORLIB_ASM, type_offset: Some(0) },
    ];
    #[cfg(not(feature = "generics"))]
    let (constructed, sites) = (Vec::new(), Vec::new());
    #[cfg(feature = "generics")]
    let (constructed, sites) = {
        let lowering = monomorphize::monomorphize_with_reference_plans(
            &mut module,
            &sources,
            &type_index,
            &field_index,
            ram_cil,
            &[],
            monomorphize::collect_reference_plans(bootstrap, &[*corlib]),
            &heirs,
            Some(&mut instantiations),
        );
        relink_generic_base_heirs(&mut module, &heirs, &lowering);
        rebind_relinked_field_refs(&mut module, &heirs, &sources, &mut field_index);
        monomorphize::name_unlowered_sites(&mut module, &sources, &lowering);
        (lowering.constructed, lowering.member_sites)
    };
    #[cfg(not(feature = "generics"))]
    let _ = &heirs;
    let _ = settle::settle(&mut module, &sources, &constructed, &sites, None, None);
    #[cfg(feature = "generics")]
    zeros::fill(&mut module, &sources, &constructed);
    module.freeze();
    (module, index, type_index, instantiations)
}

/// The assembly id of the first incremental-REPL submission delta; the persistent bootstrap
/// module owns asm 0, so deltas start one past it. Each [`load_delta`] takes the NEXT slot
/// ([`DeltaContext::next_asm`]) rather than reusing one, so every loaded delta's token space
/// stays distinct and all live deltas resolve simultaneously -- the corlib/`__Repl`/delta trio
/// (and every later delta) coexist. [`crate::Module::asm_key`] is a u64 key (the assembly in the
/// high 32 bits), so up to 256 (`u8`) assemblies can be resolved at once.
const FIRST_DELTA_ASM: u8 = 1;

/// The name-keyed state a resident corlib is resolved INTO, plus the record of what has been
/// materialized out of it so far.
///
/// It is a structure of its own because the lazy materialization walk has TWO drivers -- an
/// incremental-REPL submission ([`load_delta_with_corlib`]) and a whole program
/// ([`load_program_lazy_corlib`]) -- and only one of them has a `__Repl` type to hang session state
/// on. Everything the walk reads or writes lives here; everything specific to a persistent REPL
/// session stays in [`DeltaContext`], which owns one of these. The two drivers therefore share ONE
/// walk instead of keeping two that would have to agree.
struct CorlibResolution {
    /// The method [`NameIndex`] every loaded assembly contributes to and resolves against, so a
    /// cross-assembly call binds by name -- a declared type's base `System.Object::.ctor`, a
    /// program's call into the corlib. A lazily materialized corlib member is inserted here as it
    /// is pulled in, which is what lets the referencing assembly bind it exactly as it would bind a
    /// member of an eagerly-loaded corlib.
    index: NameIndex,
    /// The type [`TypeNameIndex`], same role for types: a type a delta DECLARES (e.g. `Foo`) is
    /// indexed here by qualified name so a LATER delta's `Foo` TypeRef -- its base reference, an
    /// `isinst` -- resolves to the same [`TypeId`], and a materialized corlib type is interned here
    /// so it is ONE session identity across every assembly that names it.
    type_index: TypeNameIndex,
    /// The cross-assembly field index, for BOTH storage kinds: a delta's or program's `ldsfld` /
    /// `ldfld` into another assembly resolves to that assembly's slot by qualified name. A
    /// materialized corlib type registers its own fields here for the same reason it registers its
    /// methods -- the referencing assembly's token and the corlib's own token are unrelated, so
    /// only the name can match them.
    field_index: FieldNameIndex,
    /// The corlib types materialized so far, by (namespace, name). When a driver introduces a
    /// dispatch key never seen before, these are the maps that must be TOPPED UP with it -- a type
    /// materialized earlier would otherwise keep the map it was built with and silently miss.
    corlib_types: Vec<(String, String)>,
    /// The type keys whose materialization is on the stack RIGHT NOW -- pushed on entry and popped
    /// on the way out, so it is empty between walks. A type is not in `type_index` until it has
    /// inherited its base's field layout, which is what makes the base recursion re-entrant, so this
    /// is what ends an `extends` chain that comes back around on itself.
    materializing: Vec<String>,
    /// Every signature key dispatched VIRTUALLY so far -- from the loaded assemblies and from the
    /// corlib bodies they pulled in. A lazily materialized type's dispatch map is populated for
    /// these keys ONLY: building the full map instead means materializing every virtual body of the
    /// type and its base chain, so merely boxing an int would drag in `ToString` and the whole
    /// format machinery behind it, which costs seconds on a constrained target. It accumulates
    /// across REPL submissions, because a type materialized by one submission may not be dispatched
    /// on until a later one.
    dispatch_keys: BTreeSet<String>,
    /// Whether the resident corlib's ENUM zeroes have been indexed into `field_index` yet.
    ///
    /// This tier never runs the eager assembly walk over the corlib, so nothing else records them,
    /// and a field typed with a corlib enum would zero to null here and to its underlying zero on
    /// the eager tier. That is a TIER DIVERGENCE, which is the one thing the two resolutions must
    /// never have -- they are meant to differ in RAM and in timing, never in an answer.
    corlib_enums_indexed: bool,
    /// Whether the classes of the exceptions the runtime raises by itself have been brought in yet.
    raised_exceptions: bool,
    /// Whether an assembly loaded so far can call `Activator.CreateInstance<T>()`. The constructor that such a
    /// call runs is named by no operand, so the walk brings in that of each type an argument could be
    /// ([`construction_rows`]).
    constructs: bool,
    /// What the assemblies walked so far can ask of the corlib through reflection.
    #[cfg(feature = "reflection")]
    reflected: ReflectedLibrary,
}

impl CorlibResolution {
    /// An empty resolution state -- no assembly loaded, nothing materialized.
    fn new() -> CorlibResolution {
        CorlibResolution {
            index: NameIndex::new(),
            type_index: TypeNameIndex::new(),
            field_index: FieldNameIndex::new(),
            corlib_types: Vec::new(),
            materializing: Vec::new(),
            dispatch_keys: BTreeSet::new(),
            corlib_enums_indexed: false,
            raised_exceptions: false,
            constructs: false,
            #[cfg(feature = "reflection")]
            reflected: ReflectedLibrary::default(),
        }
    }

    /// Whether `name`'s materialization is already on the stack -- the test that keeps a cyclic
    /// `extends` chain from recursing until the stack runs out.
    fn is_materializing(&self, name: TypeName<'_>) -> bool {
        self.materializing.contains(&type_name_key(name))
    }

    /// A resolution state seeded with an already-loaded assembly's name indices -- the REPL's
    /// bootstrap ([`load_bootstrap`]), whose types and methods a later delta must be able to name.
    fn seeded(index: NameIndex, type_index: TypeNameIndex) -> CorlibResolution {
        CorlibResolution { index, type_index, ..CorlibResolution::new() }
    }
}

/// The persistent state a [`load_delta`] caller threads across submissions: the global
/// [`crate::TypeId`] of the bootstrap's `__Repl`, the stable `field name -> instance slot` map of
/// the fields added to it so far, and the [`CorlibResolution`] every submission resolves through. A
/// submission delta references a prior field by name, which this maps back to its slot; a name
/// absent here is a NEW field the delta introduces.
pub struct DeltaContext {
    repl_type: TypeId,
    /// `__Repl` field name -> instance slot, in the stable order fields were added. The runtime
    /// contract is the field NAME (per the compiler's incremental-emit design): a delta names a
    /// persistent field by name, and the slot it occupies never moves (fields only append).
    field_slots: BTreeMap<String, u32>,
    /// The name resolution this session binds through, seeded from the bootstrap and grown by every
    /// delta -- and, on the lazy tier, by every corlib member a delta reaches.
    resolution: CorlibResolution,
    /// Each declared type's INSTANCE fields by qualified name (`namespace.type.field`) -> instance
    /// slot, recorded as a delta's types load. A later delta's cross-assembly instance FieldRef to
    /// one (e.g. `[decl]Foo::X`, an `ldfld`/`stfld`) resolves to the slot by name. Distinct from
    /// `resolution.field_index`, which the shared loader fills from the fields an assembly DEFINES:
    /// this one is filled from the slots the module actually bound, which is the only place a
    /// delta's own declared-type fields appear.
    instance_field_index: BTreeMap<String, u32>,
    /// The virtual generic methods that the submissions' types declare.
    #[cfg(feature = "generics")]
    generic_methods: SessionGenericMethods,
    /// The closed generic types the session has made.
    instantiations: monomorphize::SessionInstantiations,
    /// On the lazy tier, what of the class library the session has brought in for generics already.
    #[cfg(feature = "generics")]
    planned: PlannedLibrary,
    /// The submissions that a later one can reach, newest first.
    held: Vec<HeldSubmission>,
    /// The assembly id the NEXT submission delta loads under. Starts at [`FIRST_DELTA_ASM`] (one
    /// past the bootstrap's asm 0) and advances per [`load_delta`], so every delta gets a DISTINCT
    /// token space and all live deltas resolve simultaneously (the cap is 256 assemblies, the
    /// `u8` range -- [`crate::Module::asm_key`] folds the asm id into the high 32 bits of a u64).
    next_delta_asm: u8,
}

/// A submission that declares a type or a method for later ones, held whole ([`outlives_its_run`]). A later one can close
/// a generic type over arguments of its own: a body copied for `Box<int>` is copied out of the assembly that declares
/// `Box<T>`. And it can derive from a class, implement an interface or call either, and which method answers a call is
/// settled by what all the classes of the line declare ([`settle`]).
struct HeldSubmission {
    asm: u8,
    /// The module's type that its first `TypeDef` row is.
    type_offset: usize,
    file: Vec<u8>,
}

/// What a lazy session has brought in of its class library for the generic types its submissions name.
///
/// Each submission brings in the members it reaches, and only those members' own generic types still have to be made. So
/// the session remembers which members it has read for them, and which definitions the walk over the library has had.
#[cfg(feature = "generics")]
#[derive(Default)]
struct PlannedLibrary {
    methods: BTreeSet<u32>,
    types: BTreeSet<u32>,
    seeded: Seeded,
}

/// What the lowering will copy out of a class library that is brought in member by member, for the walk that brings in what the
/// copies call: a copy has every token of its original that does not depend on the type arguments.
#[derive(Default)]
struct Seeds {
    /// The full names of the generic types' definitions.
    definitions: Vec<String>,
    /// The generic methods, by their `MethodDef` rows.
    methods: Vec<u32>,
    /// The primitive types among the type arguments, by their names in `System`.
    arguments: Vec<String>,
}

impl Seeds {
    #[cfg(feature = "generics")]
    fn is_empty(&self) -> bool {
        self.definitions.is_empty() && self.methods.is_empty() && self.arguments.is_empty()
    }
}

/// The seeds that a walk has had.
#[cfg(feature = "generics")]
#[derive(Default)]
struct Seeded {
    definitions: BTreeSet<String>,
    methods: BTreeSet<u32>,
    arguments: BTreeSet<String>,
}

#[cfg(feature = "generics")]
impl Seeded {
    /// Where the class library stands among the assemblies of a walk, behind the program.
    const LIBRARY: usize = 1;

    /// What `sets` need of the library that the walk has not had yet; from now on it has.
    fn fresh(&mut self, sets: &[&monomorphize::Reached]) -> Seeds {
        use lamella_generics::TypeArg;
        let mut seeds = Seeds::default();
        for reached in sets {
            for wanted in &reached.types {
                if self.definitions.insert(wanted.definition.clone()) {
                    seeds.definitions.push(wanted.definition.clone());
                }
            }
            let own = reached.methods.iter().filter(|method| method.owner == Self::LIBRARY);
            seeds.methods.extend(own.map(|method| method.rid).filter(|&row| self.methods.insert(row)));
            let of_types = reached.types.iter().flat_map(|wanted| &wanted.arguments);
            let named = of_types.map(monomorphize::primitive_display_name).map(String::from);
            let of_methods = reached.methods.iter().flat_map(|method| method.type_arguments.iter().chain(&method.arguments));
            let primitive = of_methods.filter(|argument| matches!(argument, TypeArg::Primitive(_))).map(TypeArg::name);
            let primitive = primitive.filter_map(|name| name.strip_prefix("System.").map(String::from));
            for name in named.chain(primitive).filter(|name| !name.is_empty()) {
                if self.arguments.insert(name.clone()) {
                    seeds.arguments.push(name);
                }
            }
        }
        seeds.definitions.sort_unstable();
        seeds.arguments.sort_unstable();
        seeds
    }
}

/// Whether a later submission can reach something that `submission` declares: a type, or a method beside the one that runs
/// once. Most submissions are statements and declare neither.
fn outlives_its_run(submission: &Assembly<'_>) -> bool {
    let runs_once = |declared: TypeDef<'_>| {
        let mut methods = declared.methods().peekable();
        let is_module = declared.name().is_some_and(|name| name.name == "<Module>");
        (is_module || methods.peek().is_some()) && methods.all(|method| method.name().is_some_and(is_submit))
    };
    !submission.type_defs().all(runs_once)
}

/// Whether `name` is that of a submission's own method, which runs once.
fn is_submit(name: &str) -> bool {
    name.starts_with("Submit$")
}

/// What the types of a session's submissions declare of virtual generic methods. A type's own tables lack them, because such
/// a method has no body until a call names its type arguments ([`GenericCall::answer_on`]).
#[cfg(feature = "generics")]
#[derive(Default)]
struct SessionGenericMethods {
    /// By an interface's method, its signature and its interface, the method by which each declared class implements it
    /// explicitly.
    explicit: BTreeMap<(TypeId, String), BTreeMap<TypeId, MethodId>>,
    /// Those that each constructed type has from its definition, where it has any.
    of_constructed: BTreeMap<TypeId, Vec<GenericMethod>>,
}

/// A virtual generic method of a constructed type ([`SessionGenericMethods::of_constructed`]).
#[cfg(feature = "generics")]
struct GenericMethod {
    /// Its key in a dispatch map ([`sig_encode`]), or that of the interface's member that it implements explicitly.
    key: String,
    place: GenericPlace,
}

/// What a virtual generic method takes the place of.
#[cfg(feature = "generics")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum GenericPlace {
    /// Nothing: it begins a slot.
    New,
    /// The inherited method of its key.
    Inherited,
    /// This interface's member, explicitly.
    Member(TypeId),
}

#[cfg(feature = "generics")]
impl SessionGenericMethods {
    /// The RAM this record holds, by [`DeltaContext::heap_report`]'s convention.
    fn heap_bytes(&self) -> usize {
        let explicit = self.explicit.iter().map(|((_, signature), bodies)| signature.len() + 40 + bodies.len() * 8);
        let of_constructed = self.of_constructed.values().flatten().map(|method| method.key.len() + 40);
        explicit.chain(of_constructed).sum()
    }
}

/// The dispatch keys in play during one materialization pass, threaded alongside the worklist.
/// Separate from [`DeltaContext`] so the recursive materializers can hold `&mut` on the context and
/// still read the key set (and so a re-entrant call sees the same one).
struct DispatchKeys {
    /// Every key wanted so far -- the filter a type's dispatch map is built against. A call of a corlib
    /// interface's member wants that member too, by [`interface_member_key`].
    wanted: BTreeSet<String>,
    /// Keys added since the last top-up. A corlib body materialized during this pass can introduce
    /// a key of its own (`ToUpper`'s internal `sb.ToString()`), so the pass iterates to a fixpoint.
    fresh: Vec<String>,
}

impl DispatchKeys {
    /// Records `key` as dispatched, returning whether it was new.
    fn want(&mut self, key: String) -> bool {
        if self.wanted.contains(&key) {
            return false;
        }
        self.fresh.push(key.clone());
        self.wanted.insert(key);
        true
    }
}

/// The tokens the materialized corlib bodies use, gathered so the SHARED per-assembly binder passes
/// can be run over them.
///
/// The eager loader gathers exactly these sets while walking a whole assembly and then hands them to
/// [`bind_array_defaults`], [`classify_type_test_tokens`] and the rest. The lazy tier materializes a
/// SUBSET of the corlib's bodies, so it gathers the same sets over that subset and calls the very
/// same functions. Reimplementing any of them here instead would be a second copy of a rule that has
/// to agree with the first, and the classifications are exactly the kind that fail QUIETLY -- a
/// `newarr` with no element kind recorded builds an array whose elements read back as the wrong sort
/// of value, several operations away from the array that caused it.
#[derive(Default)]
struct BodyTokens {
    /// `ldstr` user strings, whose literals are bound out of the corlib's own heap.
    strings: BTreeSet<Token>,
    /// `newarr` element types (the array's element kind, and the covariance identity of the element).
    newarr: BTreeSet<Token>,
    /// `box` types, for the primitive kind a boxed value carries.
    boxes: BTreeSet<Token>,
    /// `call` through a `MethodSpec` -- a generic instantiation.
    generic_calls: BTreeSet<Token>,
    /// `newobj` targets, for the value-type and collection-ctor markings.
    newobj: BTreeSet<Token>,
    /// `ldtoken` of a TYPE, so `Type.Name` can render it.
    ldtoken_types: BTreeSet<Token>,
    /// `ldtoken` of a FIELD, which is how an array initializer reaches its RVA data blob.
    ldtoken_fields: BTreeSet<Token>,
    /// `castclass` / `isinst` / `box` / `unbox` / `unbox.any` type identities.
    type_tests: BTreeSet<Token>,
    /// `sizeof` operands.
    sizeofs: BTreeSet<Token>,
    /// The `TypeDef` token of every materialized VALUE type, which is what gives `sizeof` a size.
    value_types: Vec<Token>,
    /// The global `MethodDef` rows a value type declares, so a `newobj` of one is marked as
    /// constructing a value rather than allocating an object.
    value_type_methods: BTreeSet<u32>,
}

/// Everything one materialization pass carries: what is left to do, and what the bodies it brings in
/// will need bound once the pass settles. Bundled rather than passed as separate arguments because
/// every step of the walk threads all of it.
struct CorlibWalk {
    /// Corlib `MethodDef` rows still to materialize.
    worklist: Vec<u32>,
    /// `MemberRef`s in materialized corlib bodies, bound against the materialized index at the end
    /// of the pass -- by then the members they name are in it.
    memberrefs: BTreeSet<Token>,
    /// The dispatch keys in play during this pass.
    dispatch: DispatchKeys,
    /// The tokens the shared binder passes consume.
    tokens: BodyTokens,
    /// Whether this pass brought in the method that answers an object's type, `System.Object.GetType`.
    reads_object_types: bool,
}

impl DeltaContext {
    /// The resident RAM (bytes) this context's own name indices hold, per structure -- the
    /// session-level bookkeeping that is NOT part of the module and therefore does NOT appear in
    /// [`crate::Module::heap_report`].
    ///
    /// Every submission grows these: a delta's `Submit$N` and any type it declares are recorded by
    /// QUALIFIED NAME so a later delta can resolve them, and names are the persistent contract, so
    /// nothing here is reclaimable while the session lives. Measuring a live session's footprint
    /// from the module alone therefore UNDER-REPORTS it, which is why this exists.
    ///
    /// Sizes use the same convention as `heap_report`: a `String` key costs its bytes plus a flat
    /// per-entry allowance for the allocation and the map node.
    #[must_use]
    pub fn heap_report(&self) -> Vec<(&'static str, usize)> {
        let entry = |key: &String| key.len() + 40;
        alloc::vec![
            ("session method index", self.resolution.index.keys().map(entry).sum::<usize>()),
            ("session type index", self.resolution.type_index.keys().map(entry).sum::<usize>()),
            (
                "session field indexes",
                self.field_slots.keys().map(entry).sum::<usize>()
                    + self.resolution.field_index.statics.keys().map(entry).sum::<usize>()
                    + self.resolution.field_index.instances.keys().map(entry).sum::<usize>()
                    + self.instance_field_index.keys().map(entry).sum::<usize>(),
            ),
            #[cfg(feature = "generics")]
            ("session generic methods", self.generic_methods.heap_bytes()),
            ("session generic types", self.instantiations.heap_bytes()),
            ("session submissions held", self.held.iter().map(|held| held.file.len()).sum::<usize>()),
        ]
    }

    /// This context over a module that holds `made`, the closed generic types its bootstrap made
    /// ([`load_bootstrap_with_corlib`]).
    #[must_use]
    pub fn with_instantiations(mut self, made: monomorphize::SessionInstantiations) -> DeltaContext {
        self.instantiations = made;
        self
    }

    /// Opens an incremental-REPL context over the bootstrap's `__Repl` type. `repl_type` is the
    /// global [`crate::TypeId`] of the (initially field-less) `<repl>.__Repl` the bootstrap
    /// loaded; the caller finds it the same way [`load`] anchors a session class -- via the
    /// declaring type of `<repl>.__Repl..ctor`. `index` / `type_index` are the bootstrap's name
    /// indices ([`load_bootstrap`]), seeding cross-assembly name resolution so a delta that
    /// declares a type can chain its `.ctor` to `[bootstrap]System.Object` and a later delta can
    /// name that type. The field maps start empty (the bootstrap `__Repl` carries no declared
    /// state, and no delta has declared a type yet); each [`load_delta`] grows them.
    #[must_use]
    pub fn new(repl_type: TypeId, index: NameIndex, type_index: TypeNameIndex) -> DeltaContext {
        DeltaContext::new_at(repl_type, index, type_index, FIRST_DELTA_ASM)
    }

    /// Like [`DeltaContext::new`], but starts the FIRST submission delta at `first_delta_asm`
    /// rather than [`FIRST_DELTA_ASM`]. A bootstrap loaded ALONE owns asm 0, so its deltas start
    /// at 1; a session opened over a resident corlib ([`load_bootstrap_with_corlib`]) puts corlib
    /// at asm 0 and the bootstrap at asm 1, so its deltas start at 2. The caller passes the
    /// assembly id one past the last resident image so every delta still gets a distinct token
    /// space (the cap is 256 assemblies, the `u8` range).
    #[must_use]
    pub fn new_at(
        repl_type: TypeId,
        index: NameIndex,
        type_index: TypeNameIndex,
        first_delta_asm: u8,
    ) -> DeltaContext {
        DeltaContext {
            repl_type,
            field_slots: BTreeMap::new(),
            resolution: CorlibResolution::seeded(index, type_index),
            instance_field_index: BTreeMap::new(),
            #[cfg(feature = "generics")]
            generic_methods: SessionGenericMethods::default(),
            instantiations: monomorphize::SessionInstantiations::default(),
            #[cfg(feature = "generics")]
            planned: PlannedLibrary::default(),
            held: Vec::new(),
            next_delta_asm: first_delta_asm,
        }
    }

    /// The assembly id the NEXT [`load_delta`] will bind its delta under (one past the previous
    /// delta, starting at [`FIRST_DELTA_ASM`]). Exposed so a caller can confirm the slot a
    /// submission landed in -- e.g. asserting later submissions run at asm >= 3, past the
    /// two-assembly cap the old single-bit `asm_key` imposed.
    #[must_use]
    pub fn next_delta_asm(&self) -> u8 {
        self.next_delta_asm
    }

    /// The instance slots of the `__Repl` fields added so far (one per field added by a prior
    /// delta), so the caller can grow the live instance to match the grown type after
    /// [`load_delta`] reports new fields.
    #[must_use]
    pub fn field_count(&self) -> usize {
        self.field_slots.len()
    }
}

/// What loading one submission delta produced: the `MethodId` of its `Submit$N` (to run against
/// the persistent `__Repl` instance) and the zero-default value of each field it ADDED to
/// `__Repl`, in slot order. The caller grows the single live instance by appending these
/// defaults ([`crate::Heap::grow_instance`]) before running the method, so the new fields exist
/// on the instance the submission writes.
pub struct DeltaInfo {
    /// The `Submit$N` method to run with the persistent `__Repl` instance as its sole argument.
    pub submit: MethodId,
    /// The zero defaults of the fields this delta added to `__Repl`, in the order added (each
    /// already appended to the type's layout; the caller appends them to the live instance).
    pub new_field_defaults: Vec<Value>,
}

/// Why [`load_delta`] could not bind a submission delta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaError {
    /// The delta assembly defines no `Submit$N` method (a delta must carry exactly one).
    NoSubmitMethod,
    /// The `Submit$N` method has no IL body to run.
    SubmitHasNoBody,
    /// A `__Repl` field reference in the delta could not be typed (its `MemberRef` carried no
    /// field signature), so the runtime cannot size a new field for it.
    UntypedFieldRef,
    /// A `call` / `callvirt` / `newobj` in the delta names a member -- typically a corlib member
    /// gated out of a constrained tier's resident corlib -- that neither the lazy resolver could
    /// materialize nor an intrinsic provides. Left unbound it would trap at RUN as an opaque
    /// `UnresolvedCall`; caught at load, it is a clean REPL error carrying the qualified member name.
    UnresolvedMember(String),
    /// One spelling of an exception type that the delta names means two types, as [`LoadError::SameNamedTypes`].
    SameNamedTypes(String),
    /// A submission contains an invalid marked method or suspension call.
    InvalidAsync(String),
}

impl fmt::Display for DeltaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeltaError::NoSubmitMethod => formatter.write_str("delta defines no Submit$N method"),
            DeltaError::SubmitHasNoBody => formatter.write_str("delta Submit$N method has no body"),
            DeltaError::UntypedFieldRef => {
                formatter.write_str("delta __Repl field reference has no signature")
            }
            DeltaError::UnresolvedMember(name) => write!(
                formatter,
                "cannot resolve {name} -- no such member in the resident corlib, and no intrinsic provides it"
            ),
            DeltaError::SameNamedTypes(message) | DeltaError::InvalidAsync(message) => formatter.write_str(message),
        }
    }
}

/// Loads one incremental-REPL submission `delta` into the persistent `module`, resolving its
/// references against the bootstrap's `__Repl` (and any type a prior delta declared, recorded in
/// `context`) and binding its `Submit$N` method so it can be run by id.
///
/// The delta is a standalone assembly. At minimum it
/// carries a `Submit$N(__Repl s)` static method whose body reads/writes `__Repl` fields through
/// `MemberRef` FieldRefs and (for an expression submission) boxes its result to `object` and
/// returns it. A submission that DECLARES a type additionally carries a FULL `TypeDef` for it
/// (e.g. `Foo { int32 X; .ctor }`, in the REPL global namespace), which the loader REGISTERS into
/// the persistent module so a LATER delta can name it.
///
/// Loading is two passes:
/// 1. The shared per-assembly loader ([`load_assembly`]) runs over the delta under this delta's
///    own assembly slot ([`DeltaContext::next_delta_asm`], distinct per delta). It registers every
///    type the delta declares (field layout, vtable, `.ctor`/methods, type token, NAME index) and
///    binds `Submit$N` and all its SAME-MODULE tokens -- a `newobj`/`stfld` of a same-delta
///    declared type, and a `ldstr`. Cross-assembly METHOD calls (a declared type's base
///    `System.Object::.ctor`) and static-field references resolve by name through the persistent
///    indices the bootstrap seeded.
/// 2. A FieldRef pass binds the cross-assembly INSTANCE FieldRefs the shared loader does not
///    handle: a FieldRef whose parent names `__Repl` is matched by NAME against `context` -- a
///    known name binds to its slot; an UNKNOWN name is a NEW field, [`crate::Module::add_type_field`]
///    grows `__Repl` by it and the new default is reported in [`DeltaInfo::new_field_defaults`]; a
///    FieldRef to another declared type (e.g. `[decl]Foo::X`) binds to that field's slot by name.
///
/// The handshake "new fields = the `__Repl` references that do not resolve" still falls straight
/// out of pass 2; no side manifest is needed. The caller then grows the live instance by the
/// reported defaults and runs [`DeltaInfo::submit`].
///
/// # Errors
/// [`DeltaError::NoSubmitMethod`] / [`DeltaError::SubmitHasNoBody`] if the delta carries no
/// runnable `Submit$N`; [`DeltaError::UntypedFieldRef`] if a new `__Repl` field's `MemberRef` has
/// no signature to size it from.
pub fn load_delta<'pe>(
    module: &mut Module,
    context: &mut DeltaContext,
    delta: &Assembly<'pe>,
) -> Result<DeltaInfo, DeltaError> {
    runtime_async::check(delta, None, &[]).map_err(DeltaError::InvalidAsync)?;
    context.instantiations.forget_redeclared(delta);
    let first_type = Some(module.type_count() as TypeId);
    with_held_submissions(context, |context, held| {
        let generics = SubmissionGenerics::of(delta, || held.references(None));
        load_delta_reading(module, context, delta, SessionLibrary::None, held, generics, first_type)
    })
}

/// How a session holds its class library, for the load of a submission.
enum SessionLibrary<'l, 'c> {
    /// It holds none.
    None,
    /// The module holds it whole, and its types from the first one on.
    Whole(&'l Assembly<'c>),
    /// The module holds the members its submissions reached, and the load brings in what this one adds.
    Lazy(&'l SourceAssembly<'c>),
}

/// The submissions a session holds ([`HeldSubmission`]), read for the load of another one, the newest first.
///
/// They become the load's own list of sources ([`submission_sources`]). Each has the places and the sizes of all its tables in it, and
/// a session holds one for every class that was typed in, so a second list of them is made only where one is asked for.
struct HeldAssemblies<'h> {
    read: Vec<monomorphize::DefinitionSource<'h>>,
}

impl<'h> HeldAssemblies<'h> {
    /// The assemblies a submission's generic definitions are looked for in: the class library, then these. The lowering
    /// is given them in the same order ([`monomorphize::Instantiation::world`]).
    fn references<'r>(&self, corlib: Option<&Assembly<'r>>) -> Vec<Assembly<'r>>
    where
        'h: 'r,
    {
        let mut references = Vec::with_capacity(1 + self.read.len());
        references.extend(corlib.copied());
        references.extend(self.read.iter().map(|held| held.assembly));
        references
    }
}

/// Runs `load` with the submissions `context` holds read beside it. They are taken out of the context for it, and those
/// that `load` adds join them.
fn with_held_submissions<R>(
    context: &mut DeltaContext,
    load: impl FnOnce(&mut DeltaContext, HeldAssemblies<'_>) -> R,
) -> R {
    let earlier = core::mem::take(&mut context.held);
    let mut read = Vec::with_capacity(2 + earlier.len());
    read.extend(earlier.iter().filter_map(|held| {
        let assembly = Assembly::read(&held.file).ok()?;
        Some(monomorphize::DefinitionSource { assembly, asm: held.asm, type_offset: Some(held.type_offset) })
    }));
    let result = load(context, HeldAssemblies { read });
    context.held.extend(earlier);
    result
}

/// The closed generic types a submission needs: those it names, and those the members of the class library name that it
/// brings into a lazy session.
#[derive(Default)]
struct SubmissionGenerics {
    named: monomorphize::Reached,
    library: Vec<monomorphize::Instantiation>,
    #[cfg(feature = "generics")]
    names: monomorphize::names::Names,
}

impl SubmissionGenerics {
    /// The closed generic types `delta` names, over the definitions of `references` and its own. A submission that names
    /// none has no `TypeSpec` and no `MethodSpec`, as most have none, and then nothing is read.
    #[cfg(feature = "generics")]
    fn of<'r>(delta: &Assembly<'_>, references: impl FnOnce() -> Vec<Assembly<'r>>) -> SubmissionGenerics {
        let first_row = |table| Token::new(table, 1);
        let names_generics = delta.type_spec_signature(first_row(TYPE_SPEC)).is_some()
            || delta.method_spec_method(first_row(METHOD_SPEC)).is_some();
        let mut names = monomorphize::names::Names::default();
        let named = if names_generics {
            monomorphize::reached_by_program(delta, &references(), &mut names)
        } else {
            monomorphize::Reached::default()
        };
        SubmissionGenerics { named, library: Vec::new(), names }
    }

    /// Without generics no definition is lowered, and a site that names one keeps its mark.
    #[cfg(not(feature = "generics"))]
    fn of<'r>(_delta: &Assembly<'_>, _references: impl FnOnce() -> Vec<Assembly<'r>>) -> SubmissionGenerics {
        SubmissionGenerics::default()
    }
}

/// [`load_delta`], and the one load of a submission behind every kind of session: `library` is the class library the
/// session holds and `held` the earlier submissions it holds, read for their generic definitions and for what their classes
/// declare, and `generics` the closed generic types the submission needs. `first_type` is the first type of the module that
/// came with this submission, or `None` where code of the library came with it, which can call what any class declares.
fn load_delta_reading(
    module: &mut Module,
    context: &mut DeltaContext,
    delta: &Assembly<'_>,
    library: SessionLibrary<'_, '_>,
    held: HeldAssemblies<'_>,
    generics: SubmissionGenerics,
    first_type: Option<TypeId>,
) -> Result<DeltaInfo, DeltaError> {
    let mut submit_row: Option<u32> = None;
    let mut method_row: u32 = 0;
    for type_def in delta.type_defs() {
        for method in type_def.methods() {
            method_row += 1;
            if method.name().is_some_and(is_submit) {
                submit_row = Some(method_row);
            }
        }
    }
    let submit_row = submit_row.ok_or(DeltaError::NoSubmitMethod)?;

    let delta_asm = context.next_delta_asm;
    let type_offset = module.type_count();
    let mut heirs: Vec<GenericBaseHeir<'_>> = Vec::new();

    load_assembly_collecting(
        module,
        delta,
        ram_cil,
        delta_asm,
        &mut context.resolution.index,
        &mut context.resolution.type_index,
        &mut context.resolution.field_index,
        true,
        &mut heirs,
        &[],
    );
    // The number is this submission's from here on, also when a later step refuses it: its tokens are bound.
    context.next_delta_asm = delta_asm.saturating_add(1);

    #[cfg(feature = "generics")]
    let metadata = generics.names.metadata();
    #[cfg_attr(not(feature = "generics"), allow(unused_mut))]
    let mut sources = submission_sources(delta, (delta_asm, type_offset), &library, held);
    #[cfg(feature = "generics")]
    if let Some(assembly) = metadata.as_deref().and_then(monomorphize::names::read) {
        sources.push(named_together(assembly, context.next_delta_asm));
        context.next_delta_asm = context.next_delta_asm.saturating_add(1);
    }
    let earlier_sites = context.instantiations.sites.len();
    #[cfg(feature = "generics")]
    {
        record_explicit_generic_methods(module, context, delta, delta_asm);
        lower_submission(module, context, delta, &sources, &library, generics, &heirs)?;
        let fresh = context.instantiations.take_fresh();
        record_made_generic_methods(module, context, &sources, &fresh);
        refuse_earlier_generic_calls(module, context, (delta_asm, delta), type_offset, &fresh);
    }
    #[cfg(not(feature = "generics"))]
    let _ = (&heirs, generics.named, generics.library);
    settle_submission(module, context, &sources, &library, first_type, earlier_sites);
    if let Some(file) = delta.file().filter(|_| outlives_its_run(delta)) {
        context.held.insert(0, HeldSubmission { asm: delta_asm, type_offset, file: file.to_vec() });
    }
    index_instance_fields(module, delta, delta_asm, &mut context.instance_field_index);

    let submit = module
        .resolve(delta_asm, Token::new(METHOD_DEF, submit_row))
        .ok_or(DeltaError::SubmitHasNoBody)?;

    let new_field_defaults = bind_delta_field_refs(module, context, delta, delta_asm)?;

    Ok(DeltaInfo {
        submit,
        new_field_defaults,
    })
}

/// The assemblies beside which a submission is loaded, itself first: as assembly `at.0`, its types from `at.1` on. Then the
/// session's class library, and the submissions that it holds.
fn submission_sources<'a>(
    delta: &Assembly<'a>,
    at: (u8, usize),
    library: &SessionLibrary<'_, 'a>,
    held: HeldAssemblies<'a>,
) -> Vec<monomorphize::DefinitionSource<'a>> {
    let mut sources = held.read;
    let library = match library {
        SessionLibrary::None => None,
        SessionLibrary::Whole(corlib) => Some((**corlib, Some(0))),
        SessionLibrary::Lazy(corlib) => Some((**corlib, None)),
    };
    if let Some((assembly, type_offset)) = library {
        sources.insert(0, monomorphize::DefinitionSource { assembly, asm: LAZY_CORLIB_ASM, type_offset });
    }
    sources.insert(0, monomorphize::DefinitionSource { assembly: *delta, asm: at.0, type_offset: Some(at.1) });
    sources
}

/// Settles the calls that a submission makes, and those of the earlier ones on the classes that it brings
/// ([`settle::settle`]), and gives the fields of the constructed structures that it names their zeros (`zeros::fill`).
/// `first_type` is as for [`load_delta_reading`], and of the session's call sites of constructed types the first
/// `earlier_sites` are the earlier submissions'.
fn settle_submission(
    module: &mut Module,
    context: &mut DeltaContext,
    sources: &[monomorphize::DefinitionSource<'_>],
    library: &SessionLibrary<'_, '_>,
    mut first_type: Option<TypeId>,
    earlier_sites: usize,
) {
    let constructed = context.instantiations.constructed(sources);
    let mut asked: BTreeSet<u32> = BTreeSet::new();
    loop {
        let sites = &context.instantiations.sites;
        let submission =
            first_type.map(|first_type| settle::Submission { first_type, sites: &sites[earlier_sites..] });
        let called = matches!(library, SessionLibrary::Lazy(_)).then_some(&context.resolution.dispatch_keys);
        let mut missing = settle::settle(module, sources, &constructed, sites, submission, called);
        missing.retain(|&row| asked.insert(row));
        let SessionLibrary::Lazy(corlib) = library else {
            break;
        };
        if missing.is_empty() {
            break;
        }
        materialize_corlib_rows(module, &mut context.resolution, corlib, missing);
        first_type = None;
    }
    #[cfg(feature = "generics")]
    zeros::fill(module, sources, &constructed);
}

/// Makes the closed generic types a submission needs and its session has not made, and binds the submission's sites to
/// them and to those made before. `sources` are the submission, which is loaded, and the assemblies whose generic types it
/// can name ([`submission_sources`]), and `heirs` the classes it derives from a constructed type.
///
/// It is the lowering a whole program gets ([`monomorphize`]), with the session's record beside it: an instantiation is
/// one type for the whole session, whichever submission names it first.
#[cfg(feature = "generics")]
fn lower_submission(
    module: &mut Module,
    context: &mut DeltaContext,
    delta: &Assembly<'_>,
    sources: &[monomorphize::DefinitionSource<'_>],
    library: &SessionLibrary<'_, '_>,
    generics: SubmissionGenerics,
    heirs: &[GenericBaseHeir<'_>],
) -> Result<(), DeltaError> {
    let calls_generic_method = delta.method_spec_method(Token::new(METHOD_SPEC, 1)).is_some();
    if generics.named.types.is_empty() && generics.library.is_empty() && !calls_generic_method {
        return Ok(());
    }
    let lowering = monomorphize::monomorphize_with_reference_plans(
        module,
        sources,
        &context.resolution.type_index,
        &context.resolution.field_index,
        ram_cil,
        &generics.named.types,
        generics.library,
        heirs,
        Some(&mut context.instantiations),
    );
    if let Some(message) = &lowering.exception_of_two_meanings {
        return Err(DeltaError::SameNamedTypes(message.clone()));
    }
    if let SessionLibrary::Lazy(corlib) = library {
        materialize_copied_corlib_definitions(module, &mut context.resolution, corlib, &lowering);
    }
    relink_generic_base_heirs(module, heirs, &lowering);
    rebind_relinked_field_refs(module, heirs, sources, &mut context.resolution.field_index);
    monomorphize::name_unlowered_sites(module, sources, &lowering);
    Ok(())
}

/// Records the interfaces' generic methods that the classes of `delta`, loaded as assembly `delta_asm`, implement explicitly
/// ([`SessionGenericMethods`]).
#[cfg(feature = "generics")]
fn record_explicit_generic_methods(module: &Module, context: &mut DeltaContext, delta: &Assembly<'_>, delta_asm: u8) {
    for declared in delta.type_defs() {
        let Some(type_id) = module.type_id_of(delta_asm, declared.token()) else {
            continue;
        };
        for (body, declaration) in declared.method_impls() {
            let member = interface_member_identity(module, delta, delta_asm, declaration, &context.resolution.type_index);
            let member = member.filter(|(_, signature)| is_generic(signature));
            if let Some((member, body)) = member.zip(module.resolve(delta_asm, body)) {
                context.generic_methods.explicit.entry(member).or_default().insert(type_id, body);
            }
        }
    }
}

/// Whether the method whose signature is `signature` ([`interface_override_signature`]), or whose key ([`sig_encode`]), is
/// generic.
#[cfg(feature = "generics")]
fn is_generic(signature: &str) -> bool {
    signature.split('|').next().is_some_and(|name| name.contains('`'))
}

/// Records the virtual generic methods of the closed generic types `fresh`, which a submission made of definitions that
/// `sources` declare ([`SessionGenericMethods`]).
#[cfg(feature = "generics")]
fn record_made_generic_methods(
    module: &Module,
    context: &mut DeltaContext,
    sources: &[monomorphize::DefinitionSource<'_>],
    fresh: &[FreshInstantiation],
) {
    for &(type_id, (asm, definition)) in fresh {
        let assembly = sources.iter().find(|source| source.asm == asm).map(|source| &source.assembly);
        let Some((assembly, type_def)) = assembly.and_then(|assembly| Some((assembly, assembly.type_def(definition)?)))
        else {
            continue;
        };
        let mut generic: Vec<GenericMethod> = Vec::new();
        for method in type_def.methods().filter(|method| method.is_virtual()) {
            let Some((name, signature)) = method.name().zip(method.signature()).filter(|(_, sig)| sig.generic_param_count > 0)
            else {
                continue;
            };
            let place = if method.flags() & METHOD_NEWSLOT != 0 { GenericPlace::New } else { GenericPlace::Inherited };
            let key = sig_encode(assembly, name, &signature.parameters, signature.generic_param_count, &[]);
            generic.push(GenericMethod { key, place });
        }
        for (_, declaration) in type_def.method_impls() {
            let member = interface_member_identity(module, assembly, asm, declaration, &context.resolution.type_index);
            let member = member.filter(|(_, signature)| is_generic(signature));
            generic.extend(member.and_then(|(interface, signature)| {
                Some(GenericMethod { key: without_result(&signature)?, place: GenericPlace::Member(interface) })
            }));
        }
        if !generic.is_empty() {
            context.generic_methods.of_constructed.insert(type_id, generic);
        }
    }
}

/// A closed generic type that a submission made, and where its definition is
/// ([`monomorphize::SessionInstantiations::take_fresh`]).
#[cfg(feature = "generics")]
type FreshInstantiation = (TypeId, (u8, u32));

/// Refuses the calls of virtual generic methods that earlier submissions made, on the types that this submission brings
/// and on which another method answers them than on the type's base: that method's body was not made for those calls. The
/// types are those of `submission`, which begin at `type_offset`, and the `fresh` ones.
///
/// A call runs the body that the receiver's dispatch map has under the call's key, or else the one that the nearest base
/// has. So a type without an entry runs the body of its base, which is right where the same method answers on both
/// ([`GenericCall::answer_on`]). Where it is not, the type gets one that throws `MissingMethodException` by name.
#[cfg(feature = "generics")]
fn refuse_earlier_generic_calls(
    module: &mut Module,
    context: &mut DeltaContext,
    (submission, delta): (u8, &Assembly<'_>),
    type_offset: usize,
    fresh: &[FreshInstantiation],
) {
    let own = (0..delta.type_defs().count()).map(|index| (type_offset + index) as TypeId);
    for type_id in own.chain(fresh.iter().map(|&(type_id, ..)| type_id)) {
        let Some(base) = module.type_base(type_id) else {
            continue;
        };
        let mut calls: BTreeMap<String, MethodId> = BTreeMap::new();
        let mut above = Some(base);
        for _ in 0..module.type_count() {
            let Some(at) = above else {
                break;
            };
            calls.extend(module.sig_method_keys(at).into_iter().filter(|(key, _)| GenericCall::read(key).is_some()));
            above = module.type_base(at);
        }
        if !calls.is_empty() {
            for (key, _) in module.sig_method_keys(type_id) {
                calls.remove(&key);
            }
        }
        let mut refused: BTreeMap<String, MethodId> = BTreeMap::new();
        for (key, answer) in calls {
            let Some(call) = GenericCall::read(&key) else {
                continue;
            };
            let on = |type_id| call.answer_on(module, &context.generic_methods, type_id);
            if on(type_id) == on(base) {
                continue;
            }
            if let Some(&refused) = refused.get(&call.method) {
                module.add_sig_method(type_id, &key, refused);
                continue;
            }
            let class = String::from(module.type_full_name(type_id).unwrap_or("a class"));
            let marked = context.instantiations.new_token();
            module.mark_unlowered_generic(submission, marked);
            module.name_unlowered_generic(
                submission,
                marked,
                &alloc::format!(
                    "Method not found: '{class}.{}'. An earlier submission calls this generic method, and Lamella \
                     makes no body of a later class for such a call.",
                    call.name
                ),
            );
            let arguments = module.method(answer).map_or(1, |method| method.arg_count());
            let body = module.add_method(submission, ram_cil(&monomorphize::refused_body(marked)), arguments);
            module.add_sig_method(type_id, &key, body);
            refused.insert(call.method, body);
        }
    }
}

/// A call of a virtual generic method, read from its key in a dispatch map: in ``Tag`1<S>|MVar(0),@ITag`` the method is
/// ``Tag`1|MVar(0),``, which is how the maps have a method that a type declares ([`sig_encode`]), and `ITag` declares it.
#[cfg(feature = "generics")]
struct GenericCall<'k> {
    name: &'k str,
    /// The method's own key.
    method: String,
    /// The full name of the interface that declares the method, or of the class whose method hides an inherited one of the
    /// same key. `None` where a class declares the first one.
    declared_by: Option<&'k str>,
}

#[cfg(feature = "generics")]
impl<'k> GenericCall<'k> {
    /// `None` for a key that a type declares a method under, which has no type arguments.
    fn read(key: &'k str) -> Option<Self> {
        let (name, rest) = key.split_once('`')?;
        let (arity, call) = rest.split_at(rest.find(|at: char| !at.is_ascii_digit())?);
        let (_, parameters) = call.strip_prefix('<')?.split_once(">|")?;
        let (parameters, declared_by) = match parameters.rsplit_once('@') {
            Some((parameters, declared_by)) => (parameters, Some(declared_by)),
            None => (parameters, None),
        };
        Some(Self { name, method: alloc::format!("{name}`{arity}|{parameters}"), declared_by })
    }

    /// The method that answers this call on an object of `type_id`, by what the types declare: the class that declares it, and
    /// whether as an explicit implementation. `None` where no class has one.
    ///
    /// A class's method is in a slot, and the last override of it answers. For an interface's member, the nearest class that
    /// implements it explicitly or lists the interface decides, and from there up its explicit implementation or else its
    /// method of the same key is the one, or the last override of that (ECMA-334 4th ed 20.4.2 to 20.4.4, Interface mapping
    /// to Interface re-implementation).
    fn answer_on(&self, module: &Module, session: &SessionGenericMethods, type_id: TypeId) -> Option<(TypeId, bool)> {
        let mut line: Vec<(TypeId, Option<GenericPlace>)> = Vec::new();
        let mut next = Some(type_id);
        while let Some(class) = next.filter(|_| line.len() < module.type_count()) {
            line.push((class, self.declared_on(module, session, class)));
            next = module.type_base(class);
        }
        let slots = |class: usize| {
            let mut slots: Vec<TypeId> = Vec::new();
            for &(class, declared) in line[class..].iter().rev() {
                match (declared, slots.last_mut()) {
                    (Some(GenericPlace::Inherited), Some(last)) => *last = class,
                    (Some(_), _) => slots.push(class),
                    (None, _) => {}
                }
            }
            slots
        };
        let own = slots(0);
        let in_last_slot_of = |class: usize| Some((*own.get(slots(class).len().checked_sub(1)?)?, false));
        let Some(declared_by) = self.declared_by else {
            return own.first().map(|&class| (class, false));
        };
        let named = |type_id| module.type_full_name(type_id) == Some(declared_by);
        if let Some(class) = line.iter().position(|&(class, _)| named(class)) {
            return in_last_slot_of(class);
        }
        let bodies: Vec<&BTreeMap<TypeId, MethodId>> = session
            .explicit
            .iter()
            .filter(|((interface, signature), _)| named(*interface) && without_result(signature).as_ref() == Some(&self.method))
            .map(|(_, bodies)| bodies)
            .collect();
        let mut decided = false;
        for (position, &(class, declared)) in line.iter().enumerate() {
            if let Some(&body) = bodies.iter().find_map(|bodies| bodies.get(&class)) {
                return Some((module.method_type(body).unwrap_or(class), true));
            }
            let mut made = session.of_constructed.get(&class).into_iter().flatten();
            if made.any(|made| matches!(made.place, GenericPlace::Member(interface) if named(interface)) && made.key == self.method) {
                return Some((class, true));
            }
            let mut listed = (0..).map_while(|at| module.type_interface_at(class, at));
            decided |= listed.any(|listed| named(listed) || extends_one(module, listed, &named));
            if decided && declared.is_some() {
                return in_last_slot_of(position);
            }
        }
        None
    }

    /// What `class` itself declares under the method's key: from its table of slots, or for a constructed type from the
    /// session's record.
    fn declared_on(&self, module: &Module, session: &SessionGenericMethods, class: TypeId) -> Option<GenericPlace> {
        if let Some(made) = session.of_constructed.get(&class) {
            let own = made.iter().filter(|made| !matches!(made.place, GenericPlace::Member(_)));
            return own.into_iter().find(|made| made.key == self.method).map(|made| made.place);
        }
        let slots = |class| module.vtable_slot_keys(class).unwrap_or_default();
        let own = slots(class);
        let at = own.iter().rposition(|(key, _)| *key == self.method)?;
        match module.type_base(class).map(slots).unwrap_or_default().get(at) {
            None => Some(GenericPlace::New),
            Some((_, inherited)) if *inherited != own[at].1 => Some(GenericPlace::Inherited),
            Some(_) => None,
        }
    }
}

/// Whether the interface `type_id` extends one that `is_it` takes, by any number of steps.
#[cfg(feature = "generics")]
fn extends_one(module: &Module, type_id: TypeId, is_it: &dyn Fn(TypeId) -> bool) -> bool {
    let mut waiting = alloc::vec![type_id];
    let mut seen: BTreeSet<TypeId> = BTreeSet::new();
    while let Some(at) = waiting.pop() {
        for extended in (0..).map_while(|index| module.type_interface_at(at, index)) {
            if is_it(extended) {
                return true;
            }
            if seen.insert(extended) {
                waiting.push(extended);
            }
        }
    }
    false
}

/// `signature`, a method's whole signature ([`interface_override_signature`]), without the result, which stands first in it:
/// the key that the dispatch maps have the method under.
#[cfg(feature = "generics")]
fn without_result(signature: &str) -> Option<String> {
    let (method, types) = signature.split_once('|')?;
    let mut depth = 0_u32;
    let end = types.find(|at: char| {
        match at {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        at == ',' && depth == 0
    })?;
    Some(alloc::format!("{method}|{}", &types[end + 1..]))
}

/// Indexes every INSTANCE field of every type the delta declares by qualified name
/// (`namespace.type.field`) -> instance slot, reading the slot the shared loader already bound
/// under the field's own `FieldDef` token. A later delta's cross-assembly instance FieldRef to one
/// (e.g. `[decl]Foo::X`) is then resolvable by name in [`bind_delta_field_refs`] -- the instance
/// analog of the static-field-by-name index, which the shared loader builds but the instance one
/// it does not.
fn index_instance_fields(
    module: &Module,
    delta: &Assembly,
    delta_asm: u8,
    instance_field_index: &mut BTreeMap<String, u32>,
) {
    let mut field_row: u32 = 0;
    for type_def in delta.type_defs() {
        let declaring = type_def.name();
        for field in type_def.fields() {
            field_row += 1;
            if field.is_static() {
                continue;
            }
            let token = Token::new(FIELD, field_row);
            if let (Some(declaring), Some(name), Some(slot)) =
                (declaring, field.name(), module.field_slot(delta_asm, token))
            {
                instance_field_index.insert(field_name_key(declaring, name), slot);
            }
        }
    }
}

/// Binds every cross-assembly INSTANCE FieldRef (an `ldfld`/`stfld`/`ldflda` `MemberRef`) across
/// all of the delta's method bodies, returning the zero defaults of the `__Repl` fields the delta
/// ADDED (in the order they were added). A FieldRef to `__Repl` is grown-or-bound; a FieldRef to
/// another declared type binds to that field's slot by name. A same-module FieldDef (a delta's own
/// declared-type field, e.g. `Foo::X` in the declaring delta) is already bound by [`load_assembly`]
/// and so is skipped here (it is not a `MemberRef`).
fn bind_delta_field_refs(
    module: &mut Module,
    context: &mut DeltaContext,
    delta: &Assembly,
    delta_asm: u8,
) -> Result<Vec<Value>, DeltaError> {
    let mut new_field_defaults: Vec<Value> = Vec::new();
    for type_def in delta.type_defs() {
        for method in type_def.methods() {
            let Some(body) = delta.body_that_runs(type_def.name(), &method) else {
                continue;
            };
            for instruction in body.code.iter() {
                let Operand::Token(token) = &instruction.operand else {
                    continue;
                };
                if !matches!(
                    instruction.opcode,
                    Opcode::Ldfld | Opcode::Stfld | Opcode::Ldflda
                ) || token.table() != MEMBER_REF
                {
                    continue;
                }
                if let Some(default) = bind_delta_field(module, context, delta, delta_asm, *token)? {
                    new_field_defaults.push(default);
                }
            }
        }
    }
    Ok(new_field_defaults)
}

/// Binds one `__Repl` FieldRef token (an `ldfld`/`stfld`/`ldflda` `MemberRef`) in a delta to an
/// instance slot. A FieldRef to another DECLARED type (e.g. `[decl]Foo::X`) binds to that field's
/// slot, resolved by qualified name through the persistent instance-field index. A FieldRef to
/// `__Repl` binds to its slot by field name, adding a new field to `__Repl` if the name is unknown.
/// Returns the new field's zero default when it grew `__Repl`, or `None` otherwise.
///
/// A FieldRef to any other type is bound already, and stays as it is: one to a class library type's
/// field by the shared loader, by its name, and one to a constructed type's field by the lowering.
fn bind_delta_field(
    module: &mut Module,
    context: &mut DeltaContext,
    delta: &Assembly,
    delta_asm: u8,
    token: Token,
) -> Result<Option<Value>, DeltaError> {
    let Some(member) = delta.member_ref(token.row()) else {
        return Ok(None);
    };
    let Some(name) = member.name() else {
        return Ok(None);
    };
    let Some(declaring) = delta.type_token_name(member.parent()) else {
        return Ok(None);
    };
    if let Some(&slot) = context.instance_field_index.get(&field_name_key(declaring, name)) {
        module.bind_field(delta_asm, token, slot);
        return Ok(None);
    }
    if module.type_full_name(context.repl_type) != Some(full_type_name(declaring).as_str()) {
        return Ok(None);
    }
    if let Some(&slot) = context.field_slots.get(name) {
        module.bind_field(delta_asm, token, slot);
        return Ok(None);
    }
    let signature = member.field_type().ok_or(DeltaError::UntypedFieldRef)?;
    let mut default = default_field_value_of(
        delta,
        Some(signature.clone()),
        &context.resolution.field_index.enum_zeros,
    );
    if let Some(zero) = pending_struct_field_type(&default, Some(signature))
        .and_then(|value_type| type_index_key(delta, value_type))
        .and_then(|key| context.resolution.type_index.get(&key).copied())
        .and_then(|type_id| module.type_field_defaults(type_id))
    {
        default = Value::Struct(zero.into_boxed_slice());
    }
    #[cfg(feature = "generics")]
    if let Some(zero) = member
        .field_type()
        .filter(|signature| matches!(signature, SigType::GenericInst { .. }))
        .and_then(|signature| monomorphize::spell_site(delta, &signature))
        .and_then(|name| context.instantiations.type_named(&name))
        .filter(|&type_id| module.type_is_value_type(type_id))
        .and_then(|type_id| module.type_field_defaults(type_id))
    {
        default = Value::Struct(zero.into_boxed_slice());
    }
    let slot = module
        .add_type_field(context.repl_type, default.clone())
        .unwrap_or(0);
    module.bind_field(delta_asm, token, slot);
    context.field_slots.insert(String::from(name), slot);
    Ok(Some(default))
}


/// The assembly id a lazily-materialized corlib occupies -- 0, exactly the slot the EAGER tier gives
/// corlib, so the bootstrap (asm 1) and submissions (asm 2+) lay out identically either way and a
/// delta resolves to the same ids under lazy as under eager.
const LAZY_CORLIB_ASM: u8 = 0;

/// What one instruction REACHES, for the purposes of lazy materialization.
///
/// There are two walks -- over the bodies of the assembly that REFERENCES the corlib, and over each
/// corlib body materialized in turn -- and they resolve their operands differently (by name across
/// the assembly seam, by row within the corlib). What must NOT differ is the rule for what counts as
/// reaching something, so both consult this one classification rather than each carrying a list of
/// opcodes that would have to be kept in step by hand.
enum Reaches {
    /// A `call` / `callvirt` / `newobj` / `ldftn` / `ldvirtftn` target: the member itself has to
    /// resolve.
    ///
    /// A function pointer names a member as surely as a call does. The difference is only WHEN the
    /// member is invoked, and a delegate built here and called later is the case that makes the two
    /// opcode families indistinguishable for reachability: a method whose only reference is a
    /// delegate construction has to be materialized just the same.
    Member,
    /// A type named directly. A reached TYPE is as much a reference as a reached member:
    /// `box System.Int32` then a `callvirt` on the box resolves its receiver type THROUGH that
    /// token, so an unmaterialized type leaves dispatch with no runtime type and the call silently
    /// keeps the base method.
    Type,
    /// A field. Its DECLARING type is what has to be materialized -- the slot the reference binds to
    /// does not exist until the type's layout does, and a static's cell is filled by the type's
    /// `.cctor`.
    Field,
    /// A `ldstr` user string, which needs its literal bound and `System.String` present.
    Text,
    /// Nothing that has to be materialized.
    Nothing,
}

/// The single classification both materialization walks consult ([`Reaches`]).
fn reaches(opcode: Opcode) -> Reaches {
    match opcode {
        Opcode::Call | Opcode::Callvirt | Opcode::Newobj | Opcode::Ldftn | Opcode::Ldvirtftn => {
            Reaches::Member
        }
        Opcode::Box
        | Opcode::Unbox
        | Opcode::UnboxAny
        | Opcode::Castclass
        | Opcode::Isinst
        | Opcode::Newarr
        | Opcode::Ldtoken
        | Opcode::Constrained
        | Opcode::Initobj
        | Opcode::Sizeof
        | Opcode::Ldelem
        | Opcode::Ldelema
        | Opcode::Stelem
        | Opcode::Ldobj
        | Opcode::Stobj
        | Opcode::Cpobj
        | Opcode::Mkrefany
        | Opcode::Refanyval => Reaches::Type,
        Opcode::Ldsfld
        | Opcode::Stsfld
        | Opcode::Ldsflda
        | Opcode::Ldfld
        | Opcode::Stfld
        | Opcode::Ldflda => Reaches::Field,
        Opcode::Ldstr => Reaches::Text,
        _ => Reaches::Nothing,
    }
}

/// The types that the signatures behind a body's operands name: the element type of an array, the type
/// arguments of a constructed type, and those of a generic call. An operand names the signature and never
/// such a type, so the walk over the assembly that references the class library reads the signatures too and
/// brings in what they name.
#[derive(Default)]
struct SignatureTypes {
    /// The types of other assemblies among them, as the `TypeRef` tokens the signatures hold. A `TypeDef` is the
    /// assembly's own type.
    tokens: Vec<Token>,
    /// The primitives, `string`, `object` and `void` among them, by their names in `System`: a signature holds no token
    /// of one.
    primitives: BTreeSet<&'static str>,
    /// The signatures read already.
    read: BTreeSet<Token>,
}

impl SignatureTypes {
    /// Adds the types the signature behind `token` names, once for each signature: a `TypeSpec`'s, a
    /// `MethodSpec`'s and its method's, and that of the constructed type a `MemberRef` is a member of.
    fn add(&mut self, assembly: &Assembly, token: Token) {
        let signatures = match token.table() {
            TYPE_SPEC if self.read.insert(token) => assembly.type_spec_signature(token).into_iter().collect(),
            METHOD_SPEC if self.read.insert(token) => {
                if let Some(method) = assembly.method_spec_method(token) {
                    self.add(assembly, method);
                }
                assembly.method_spec_instantiation(token).unwrap_or_default()
            }
            MEMBER_REF => {
                let parent = assembly.member_ref(token.row()).map(|member| member.parent());
                if let Some(parent) = parent.filter(|parent| parent.table() == TYPE_SPEC) {
                    self.add(assembly, parent);
                }
                return;
            }
            _ => return,
        };
        each_type_named(signatures, &mut |named| match named {
            NamedType::Token(token) if token.table() == TYPE_REF => self.tokens.push(token),
            NamedType::Token(_) => {}
            NamedType::System(name) => {
                self.primitives.insert(name);
            }
        });
    }
}

/// A type as a signature names it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NamedType {
    /// By its token, in the assembly that the signature is written in.
    Token(Token),
    /// By its name in `System`: a primitive, `string`, `object` or `void`, none of which a signature holds a token of.
    System(&'static str),
}

/// Hands `found` each type that `signatures` name: an array's element type, what a pointer or a reference is to, and the
/// arguments of a constructed type, but not its definition.
fn each_type_named(mut signatures: Vec<SigType>, found: &mut dyn FnMut(NamedType)) {
    while let Some(signature) = signatures.pop() {
        match signature {
            SigType::Class(named) | SigType::ValueType(named) => found(NamedType::Token(named)),
            SigType::SzArray(element) | SigType::Pointer(element) | SigType::ByRef(element) => signatures.push(*element),
            SigType::Array { element, .. } => signatures.push(*element),
            SigType::GenericInst { arguments, .. } => signatures.extend(arguments),
            SigType::Void => found(NamedType::System("Void")),
            other => {
                let name = monomorphize::primitive_display_name(&other);
                if !name.is_empty() {
                    found(NamedType::System(name));
                }
            }
        }
    }
}

/// One corlib field's materialization inputs: the corlib's own metadata token for it, its NAME, and
/// its zero default value. The name is not decoration -- a referencing assembly's `MemberRef` to
/// this field carries that assembly's own token, which the corlib never bound, so the two are
/// matched by qualified NAME through [`FieldNameIndex`] exactly as methods are.
struct CorlibField {
    token: Token,
    name: String,
    default: Value,
    /// The value type this field's zero is still WAITING on, or `None` when `default` is final.
    /// A struct-typed field's zero is a zero INSTANCE, so the type has to be materialized before
    /// the zero exists -- the same dependency the base type has, resolved the same way.
    pending_struct: Option<Token>,
}

/// What materializing one corlib type needs from its `TypeDef`.
struct CorlibTypeDef {
    /// The `extends` token -- row 0 when the type has no base.
    extends: Token,
    /// The interfaces it declares, as tokens to be resolved once each interface type exists.
    interfaces: Vec<Token>,
    /// Its own instance fields, in declaration order (they follow the base's layout).
    instance_fields: Vec<CorlibField>,
    /// Its own non-literal static fields.
    static_fields: Vec<CorlibField>,
}

/// Loads the incremental-REPL bootstrap for a LAZY corlib session: the bootstrap takes asm 1,
/// reserving asm 0 for corlib members materialized on demand ([`load_delta_with_corlib`]). NO corlib
/// is loaded into RAM here -- only the members a submission actually references get pulled in later,
/// from a flash-resident corlib. Submissions start at asm 2 ([`DeltaContext::new_at`]).
#[must_use]
pub fn load_bootstrap_lazy_corlib<'pe>(
    bootstrap: &Assembly<'pe>,
) -> (Module, NameIndex, TypeNameIndex) {
    let mut module = Module::new();
    let mut index = NameIndex::new();
    let mut type_index = TypeNameIndex::new();
    let mut field_index = FieldNameIndex::new();
    load_assembly(
        &mut module,
        bootstrap,
        ram_cil,
        1,
        &mut index,
        &mut type_index,
        &mut field_index,
        true,
    );
    module.freeze();
    (module, index, type_index)
}

/// The assembly id a PROGRAM takes under lazy resolution when no library is loaded beside it -- 1,
/// one past [`LAZY_CORLIB_ASM`], which is the same pair the eager [`load_with_corlib`] uses, so a
/// program's tokens are keyed identically whichever tier loaded it. Libraries take the ids from here
/// up and the program the one after the last of them, as on the eager tier.
const LAZY_PROGRAM_ASM: u8 = 1;

/// Why a program could not be loaded against a lazily-resolved resident corlib.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LazyLoadError {
    /// The program itself is not runnable -- it names no entry point, or its entry point has no
    /// body. Nothing to do with the corlib.
    Load(LoadError),
    /// A `call` / `callvirt` / `newobj` in the program names a member -- typically a corlib member
    /// gated out of a constrained tier's resident corlib -- that neither the lazy resolver could
    /// materialize, nor a library loaded beside it declares, nor an intrinsic provides. Left unbound
    /// it would trap at RUN as an opaque `UnresolvedCall`, on a device with nobody watching; caught
    /// at load, it names the member while the deploying host is still listening.
    UnresolvedMember(String),
}

impl From<LoadError> for LazyLoadError {
    fn from(error: LoadError) -> LazyLoadError {
        LazyLoadError::Load(error)
    }
}

impl fmt::Display for LazyLoadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LazyLoadError::Load(error) => error.fmt(formatter),
            LazyLoadError::UnresolvedMember(name) => write!(
                formatter,
                "cannot resolve {name} -- no such member in the resident corlib or a library loaded \
                 with it, and no intrinsic provides it"
            ),
        }
    }
}

/// Loads a whole PROGRAM against a flash-resident `corlib`, materializing only the corlib members
/// the program reaches (and their transitive closure) -- [`load_with_corlib`]'s constrained-tier
/// twin.
///
/// The eager [`load_with_corlib`] loads the corlib whole, which costs about a megabyte of RAM and is
/// the right answer wherever RAM is ample. A 256 KB part cannot pay it, so this path keeps the corlib
/// in flash and pulls in a working set instead: the members the program's own IL names, everything
/// those bodies call in turn, the types they box or cast to, the fields they read, and each reached
/// type's `.cctor`.
///
/// It is a STRATEGY and never a semantic. The corlib takes the same assembly slot
/// ([`LAZY_CORLIB_ASM`]) and the program the same one ([`LAZY_PROGRAM_ASM`]) as under the eager
/// tier, every member is resolved by the same name key, and a materialized type is registered with
/// the same base link, value-type flag, field layout, static slot range and dispatch map the eager
/// loader would give it -- so the program must produce the same output and the same exit value
/// either way. That equivalence is what lets the roomy tier stand as a preview of the constrained
/// one.
///
/// The same walk serves an incremental-REPL submission ([`load_delta_with_corlib`]); only the
/// subject differs.
///
/// # Errors
/// [`LazyLoadError::Load`] if the program names no entry point or its entry point has no body;
/// [`LazyLoadError::UnresolvedMember`] naming the member if the program calls something the resident
/// corlib does not carry and no intrinsic provides.
pub fn load_program_lazy_corlib<'c, 'p>(
    corlib: &SourceAssembly<'c>,
    program: &SourceAssembly<'p>,
) -> Result<Program, LazyLoadError> {
    let mut loaded = load_program_lazy_corlib_unfrozen(corlib, program)?;
    loaded.module.freeze();
    Ok(loaded)
}

/// [`load_program_lazy_corlib`] WITHOUT the final freeze -- the lazy tier's bake entry, as
/// [`load_unfrozen`] is the single-assembly one: the reachability trim must scrub the still-mutable
/// builders, and [`Module::write_baked`] freezes afterwards. A module this returns is NOT ready to
/// run.
///
/// # Errors
/// As [`load_program_lazy_corlib`].
pub fn load_program_lazy_corlib_unfrozen<'c, 'p>(
    corlib: &SourceAssembly<'c>,
    program: &SourceAssembly<'p>,
) -> Result<Program, LazyLoadError> {
    load_program_lazy_corlib_with_libraries_unfrozen(corlib, &[], program)
}

/// [`load_program_lazy_corlib`] with LIBRARY assemblies between the corlib and the program --
/// `System.Device.Gpio`, the board assembly that binds a board's buses, any library a project
/// references. The corlib is still materialized member by member; each library is loaded WHOLE, as
/// the program is, after every library it references.
///
/// The assembly ids are [`load_with_corlib_and_libraries`]'s: the corlib 0, the libraries 1..=N in
/// the order [`referenced_libraries`] returns them, the program N+1. So a token is keyed the same way
/// on either tier, and the libraries bind each other and the corlib by name as they do there.
///
/// **THE CORLIB IS THE PART MATERIALIZED, BECAUSE IT IS THE PART A PROGRAM USES LEAST OF.** A program
/// reaches a few hundred of the corlib's members, and a corlib loaded whole is most of a baked image
/// whatever the trim keeps.
///
/// # Errors
/// As [`load_program_lazy_corlib`], and [`LazyLoadError::Load`] when the libraries reference each
/// other in a cycle or one demands what this runtime does not implement.
///
/// # Panics
/// If given more than 253 libraries, as [`load_with_corlib_and_libraries`].
pub fn load_program_lazy_corlib_with_libraries<'c, 'l, 'p>(
    corlib: &SourceAssembly<'c>,
    libraries: &[SourceAssembly<'l>],
    program: &SourceAssembly<'p>,
) -> Result<Program, LazyLoadError> {
    let mut loaded = load_program_lazy_corlib_with_libraries_unfrozen(corlib, libraries, program)?;
    loaded.module.freeze();
    Ok(loaded)
}

/// [`load_program_lazy_corlib_with_libraries`] WITHOUT the final freeze -- the bake's entry, as
/// [`load_program_lazy_corlib_unfrozen`] is for a program alone.
///
/// # Errors
/// As [`load_program_lazy_corlib_with_libraries`].
///
/// # Panics
/// As [`load_program_lazy_corlib_with_libraries`].
pub fn load_program_lazy_corlib_with_libraries_unfrozen<'c, 'l, 'p>(
    corlib: &SourceAssembly<'c>,
    libraries: &[SourceAssembly<'l>],
    program: &SourceAssembly<'p>,
) -> Result<Program, LazyLoadError> {
    assert!(
        libraries.len() <= usize::from(u8::MAX) - 2,
        "assembly ids are 8-bit: corlib + at most {} libraries + the program",
        usize::from(u8::MAX) - 2
    );
    if program.image().entry_point_token() == 0 {
        return Err(LoadError::NoEntryPoint.into());
    }
    let ordered: Vec<SourceAssembly<'l>> = {
        let order = library_load_order(libraries)?;
        order.into_iter().map(|position| libraries[position].clone()).collect()
    };
    let libraries: &[SourceAssembly<'l>] = &ordered;
    {
        let assemblies: Vec<&Assembly<'_>> = libraries.iter().collect();
        refuse_unmet_demands(&assemblies)?;
        let mut all: Vec<&Assembly<'_>> = Vec::with_capacity(assemblies.len() + 2);
        all.push(corlib);
        all.extend(assemblies);
        all.push(program);
        runtime_async::check_all(Some(corlib), &all)?;
        refuse_same_named_types(&all)?;
    }
    let library_asm = |position: usize| LAZY_PROGRAM_ASM + position as u8;
    let program_asm = library_asm(libraries.len());
    let mut module = Module::new();
    let mut resolution = CorlibResolution::new();
    resolution.constructs = monomorphize::construct::constructs(program)
        || libraries.iter().any(|library| monomorphize::construct::constructs(library));
    #[cfg(feature = "generics")]
    let references: Vec<Assembly<'_>> = {
        let mut references: Vec<Assembly<'_>> = Vec::with_capacity(1 + libraries.len());
        references.push(corlib.clone());
        references.extend(libraries.iter().cloned());
        references
    };
    #[cfg(feature = "generics")]
    let mut names = monomorphize::names::Names::default();
    #[cfg(feature = "generics")]
    let (reached, by_libraries) = (
        monomorphize::reached_by_program(program, &references, &mut names),
        monomorphize::reached_by_later_references(program, &references, &mut names),
    );
    #[cfg(feature = "generics")]
    let mut seeded = Seeded::default();
    #[cfg(feature = "generics")]
    let seeds = seeded.fresh(&[&reached, &by_libraries]);
    #[cfg(not(feature = "generics"))]
    let seeds = Seeds::default();
    for library in libraries {
        materialize_corlib_refs(&mut module, &mut resolution, library, corlib, &Seeds::default(), None);
    }
    materialize_corlib_refs(&mut module, &mut resolution, program, corlib, &seeds, None);
    #[cfg(feature = "runtime-async")]
    if let Some(rows) = runtime_async::required_rows(corlib, libraries, program) {
        materialize_corlib_rows(&mut module, &mut resolution, corlib, rows);
    }
    #[cfg(feature = "generics")]
    let plans: Vec<monomorphize::Instantiation> = {
        loop {
            let (methods, types) = materialized_corlib_rows(&module, &resolution, corlib);
            let corlib_plan = monomorphize::reached_by_reference_rows(program, &references, &methods, &types, &mut names);
            let fresh = seeded.fresh(&[&corlib_plan]);
            if fresh.is_empty() {
                let mut plans = by_libraries.types;
                plans.extend(corlib_plan.types);
                break plans;
            }
            let mut walk = CorlibWalk {
                worklist: Vec::new(),
                memberrefs: BTreeSet::new(),
                dispatch: DispatchKeys {
                    wanted: core::mem::take(&mut resolution.dispatch_keys),
                    fresh: Vec::new(),
                },
                tokens: BodyTokens::default(),
                reads_object_types: false,
            };
            seed_generic_definitions(&mut module, &mut resolution, corlib, &mut walk, &fresh);
            drain_corlib_walk(&mut module, &mut resolution, corlib, walk);
        }
    };
    let mut heirs: Vec<GenericBaseHeir<'_>> = Vec::new();
    let mut library_type_offsets: Vec<usize> = Vec::with_capacity(libraries.len());
    for (position, library) in libraries.iter().enumerate() {
        library_type_offsets.push(module.type_count());
        load_assembly_collecting(
            &mut module,
            library,
            flash_cil,
            library_asm(position),
            &mut resolution.index,
            &mut resolution.type_index,
            &mut resolution.field_index,
            true,
            &mut heirs,
            &[corlib],
        );
    }
    let program_type_offset = module.type_count();
    let entry = load_assembly_collecting(
        &mut module,
        program,
        flash_cil,
        program_asm,
        &mut resolution.index,
        &mut resolution.type_index,
        &mut resolution.field_index,
        true,
        &mut heirs,
        &[corlib],
    );
    let mut sources = alloc::vec![
        monomorphize::DefinitionSource {
            assembly: program.clone(),
            asm: program_asm,
            type_offset: Some(program_type_offset),
        },
        monomorphize::DefinitionSource {
            assembly: corlib.clone(),
            asm: LAZY_CORLIB_ASM,
            type_offset: None,
        },
    ];
    for (position, library) in libraries.iter().enumerate() {
        sources.push(monomorphize::DefinitionSource {
            assembly: library.clone(),
            asm: library_asm(position),
            type_offset: Some(library_type_offsets[position]),
        });
    }
    #[cfg(feature = "generics")]
    let metadata = names.metadata();
    #[cfg(feature = "generics")]
    let metadata = metadata.as_deref().map(resident_bytes);
    #[cfg(feature = "generics")]
    sources.extend(metadata.and_then(monomorphize::names::read).map(|assembly| named_together(assembly, program_asm + 1)));
    #[cfg(not(feature = "generics"))]
    let (constructed, sites) = (Vec::new(), Vec::new());
    #[cfg(feature = "generics")]
    let (constructed, sites) = {
        let lowering = monomorphize::monomorphize_with_reference_plans(
            &mut module,
            &sources,
            &resolution.type_index,
            &resolution.field_index,
            flash_cil,
            &reached.types,
            plans,
            &heirs,
            None,
        );
        if let Some(message) = &lowering.exception_of_two_meanings {
            return Err(LoadError::SameNamedTypes(message.clone()).into());
        }
        materialize_copied_corlib_definitions(&mut module, &mut resolution, corlib, &lowering);
        relink_generic_base_heirs(&mut module, &heirs, &lowering);
        rebind_relinked_field_refs(&mut module, &heirs, &sources, &mut resolution.field_index);
        monomorphize::name_unlowered_sites(&mut module, &sources, &lowering);
        #[cfg(feature = "runtime-async")]
        runtime_async::install(&mut module, &sources, &lowering)?;
        (lowering.constructed, lowering.member_sites)
    };
    #[cfg(not(feature = "generics"))]
    let _ = &heirs;
    let mut asked: BTreeSet<u32> = BTreeSet::new();
    loop {
        let mut missing = settle::settle(&mut module, &sources, &constructed, &sites, None, Some(&resolution.dispatch_keys));
        missing.retain(|&row| asked.insert(row));
        if missing.is_empty() {
            break;
        }
        materialize_corlib_rows(&mut module, &mut resolution, corlib, missing);
    }
    #[cfg(feature = "generics")]
    zeros::fill(&mut module, &sources, &constructed);
    let entry = entry.ok_or(LoadError::EntryHasNoBody)?;
    if let Some(name) = first_unresolved_call(&module, program, program_asm, corlib, libraries, None) {
        return Err(LazyLoadError::UnresolvedMember(name));
    }
    #[cfg(feature = "csharp-1-and-2-rules")]
    bind_csharp_rules(&mut module, corlib, entry);
    Ok(Program { module, entry })
}

/// Like [`load_delta`], but resolves the submission's references to a MANAGED corlib member (one
/// with a real IL body -- not a `[RuntimeProvided]` intrinsic the [`bind_bcl_calls`] fallback already
/// recognizes) against a flash-resident `corlib`, materializing only the members the delta reaches
/// (and their transitive closure) into the session module first. This is the LAZY corlib-resolution
/// tier: RAM tracks the working set, not the whole corlib.
///
/// # Errors
/// As [`load_delta`].
pub fn load_delta_with_corlib<'d, 'c>(
    module: &mut Module,
    context: &mut DeltaContext,
    delta: &Assembly<'d>,
    corlib: &SourceAssembly<'c>,
) -> Result<DeltaInfo, DeltaError> {
    runtime_async::check(delta, Some(corlib), &[corlib]).map_err(DeltaError::InvalidAsync)?;
    context.instantiations.forget_redeclared(delta);
    with_held_submissions(context, |context, held| load_lazily(module, context, delta, corlib, held))
}

/// The load behind [`load_delta_with_corlib`], beside the submissions the session holds.
fn load_lazily(
    module: &mut Module,
    context: &mut DeltaContext,
    delta: &Assembly<'_>,
    corlib: &SourceAssembly<'_>,
    held: HeldAssemblies<'_>,
) -> Result<DeltaInfo, DeltaError> {
    let before = (module.type_count(), module.method_count());
    #[cfg_attr(not(feature = "generics"), allow(unused_mut))]
    let mut generics = SubmissionGenerics::of(delta, || held.references(Some(corlib)));
    #[cfg(feature = "generics")]
    let seeds = context.planned.seeded.fresh(&[&generics.named]);
    #[cfg(not(feature = "generics"))]
    let seeds = Seeds::default();
    let delta_asm = context.next_delta_asm;
    context.resolution.constructs |= monomorphize::construct::constructs(delta);
    materialize_corlib_refs(module, &mut context.resolution, delta, corlib, &seeds, Some(delta_asm));
    #[cfg(feature = "generics")]
    {
        generics.library = plan_library_members(module, context, delta, corlib, &held, &mut generics.names);
    }
    let first_type = ((module.type_count(), module.method_count()) == before).then_some(before.0 as TypeId);
    let info = load_delta_reading(module, context, delta, SessionLibrary::Lazy(corlib), held, generics, first_type)?;
    if let Some(name) = first_unresolved_call(module, delta, delta_asm, corlib, &[], Some(&context.resolution.type_index)) {
        return Err(DeltaError::UnresolvedMember(name));
    }
    Ok(info)
}

/// Like [`load_delta`], for a session whose module holds the class library whole: `corlib` is the library its
/// bootstrap was loaded over ([`load_bootstrap_with_corlib`]).
///
/// Every type and every body of the library is loaded already, so nothing is brought in here. What the module does not
/// hold is which of those bodies a call in `delta` reaches where the tables of a library type do not tell: that is
/// recorded for each call site, and `delta` adds call sites. So the library is read for them ([`settle`]).
///
/// # Errors
/// As [`load_delta`].
pub fn load_delta_over_corlib<'d, 'c>(
    module: &mut Module,
    context: &mut DeltaContext,
    delta: &Assembly<'d>,
    corlib: &Assembly<'c>,
) -> Result<DeltaInfo, DeltaError> {
    runtime_async::check(delta, Some(corlib), &[corlib]).map_err(DeltaError::InvalidAsync)?;
    context.instantiations.forget_redeclared(delta);
    let first_type = Some(module.type_count() as TypeId);
    with_held_submissions(context, |context, held| {
        let generics = SubmissionGenerics::of(delta, || held.references(Some(corlib)));
        load_delta_reading(module, context, delta, SessionLibrary::Whole(corlib), held, generics, first_type)
    })
}

/// The closed generic types that the class library's members name which the session has brought in since it last asked.
/// The definitions of those types are brought in for them, with what their bodies reach, until nothing new is named:
/// the rounds a whole program's load runs ([`load_program_lazy_corlib`]), over the members this submission added.
#[cfg(feature = "generics")]
fn plan_library_members<'c>(
    module: &mut Module,
    context: &mut DeltaContext,
    delta: &Assembly<'_>,
    corlib: &SourceAssembly<'c>,
    held: &HeldAssemblies<'_>,
    names: &mut monomorphize::names::Names,
) -> Vec<monomorphize::Instantiation> {
    let mut references = Vec::new();
    let mut plan = Vec::new();
    loop {
        let (mut methods, mut types) = materialized_corlib_rows(module, &context.resolution, corlib);
        methods.retain(|&row| context.planned.methods.insert(row));
        types.retain(|&row| context.planned.types.insert(row));
        if methods.is_empty() && types.is_empty() {
            return plan;
        }
        if references.is_empty() {
            references = held.references(Some(corlib));
        }
        let named = monomorphize::reached_by_reference_rows(delta, &references, &methods, &types, names);
        let seeds = context.planned.seeded.fresh(&[&named]);
        plan.extend(named.types);
        if seeds.is_empty() {
            return plan;
        }
        let resolution = &mut context.resolution;
        let mut walk = CorlibWalk {
            worklist: Vec::new(),
            memberrefs: BTreeSet::new(),
            dispatch: DispatchKeys { wanted: core::mem::take(&mut resolution.dispatch_keys), fresh: Vec::new() },
            tokens: BodyTokens::default(),
            reads_object_types: false,
        };
        seed_generic_definitions(module, resolution, corlib, &mut walk, &seeds);
        drain_corlib_walk(module, resolution, corlib, walk);
    }
}

/// The first `call` / `callvirt` / `newobj` MemberRef in any of `assembly`'s method bodies that
/// resolves to NOTHING in `module` after loading -- a member the lazy resolver could not materialize
/// and no intrinsic provides (a corlib member gated out of a constrained tier is the common case).
/// Returns its qualified name so the caller can reject the load LOUDLY, rather than let it trap at
/// run as an opaque `UnresolvedCall`. Only `MemberRef` targets are checked -- a same-assembly
/// `MethodDef` is bound by [`load_assembly`] and never misses -- and a `[DllImport]` P/Invoke target
/// is excluded, its absence on a device being a distinct expected trap, not a corlib miss. Nor is a
/// reference the corlib declares ABSTRACTLY ([`corlib_declares_abstract`]): that token is unbound
/// under both tiers by design, so reporting it would refuse a program the eager tier runs.
///
/// `session` is a session's own type index: a call that names a type an earlier submission declared is the same case,
/// because the compiler bound it against that type and only an abstract or an interface member is left unbound there.
fn first_unresolved_call(
    module: &Module,
    assembly: &Assembly,
    asm: u8,
    corlib: &Assembly,
    libraries: &[SourceAssembly<'_>],
    session: Option<&TypeNameIndex>,
) -> Option<String> {
    for type_def in assembly.type_defs() {
        for method in type_def.methods() {
            let Some(body) = assembly.body_that_runs(type_def.name(), &method) else {
                continue;
            };
            for instruction in body.code.iter() {
                if !matches!(
                    instruction.opcode,
                    Opcode::Call | Opcode::Callvirt | Opcode::Newobj | Opcode::Ldftn | Opcode::Ldvirtftn
                ) {
                    continue;
                }
                let Operand::Token(token) = &instruction.operand else {
                    continue;
                };
                if token.table() != MEMBER_REF {
                    continue;
                }
                if assembly
                    .member_ref(token.row())
                    .is_some_and(|member| member.parent().table() == TYPE_SPEC)
                {
                    continue;
                }
                if module.resolve(asm, *token).is_some()
                    || module.is_delegate_ctor(asm, *token)
                    || module.delegate_invoke(asm, *token).is_some()
                    || module.pinvoke_target(asm, token.0).is_some()
                    || declares_abstract(corlib, assembly, *token)
                    || libraries.iter().any(|library| declares_abstract(library, assembly, *token))
                    || session.is_some_and(|types| names_a_declared_type(types, corlib, assembly, *token))
                    || lamella_metadata::runtime_async::helper_reference(assembly, Some(corlib), *token).is_some()
                {
                    continue;
                }
                return Some(member_ref_display_name(assembly, *token));
            }
        }
    }
    None
}

/// Whether the `MemberRef` `token` of a submission names a member of a type an earlier submission declared: a type of
/// the session's index that the class library does not define.
fn names_a_declared_type(session: &TypeNameIndex, corlib: &Assembly, delta: &Assembly, token: Token) -> bool {
    let Some(parent) = delta.member_ref(token.row()).map(|member| member.parent()) else {
        return false;
    };
    type_index_key(delta, parent).is_some_and(|key| {
        session.contains_key(&key)
            && !corlib.type_defs().any(|defined| type_index_key(corlib, defined.token()).as_ref() == Some(&key))
    })
}

/// A `MemberRef`'s qualified `Namespace.Type::method` name (best-effort) for a load diagnostic.
fn member_ref_display_name(assembly: &Assembly, token: Token) -> String {
    let member = assembly.member_ref(token.row());
    let name = member.as_ref().and_then(|member| member.name()).unwrap_or("<unknown>");
    match member.as_ref().and_then(|member| assembly.type_token_name(member.parent())) {
        Some(parent) if !parent.namespace.is_empty() => {
            alloc::format!("{}.{}::{}", parent.namespace, parent.name, name)
        }
        Some(parent) => alloc::format!("{}::{}", parent.name, name),
        None => String::from(name),
    }
}

/// Seeds `resolution`'s name indices with every managed corlib member `assembly` references (and
/// their transitive corlib closure), pulling each from `corlib` into the module under
/// [`LAZY_CORLIB_ASM`].
///
/// This is the ONE materialization walk, and it is driven by both lazy entry points -- a REPL
/// submission ([`load_delta_with_corlib`]) and a whole program ([`load_program_lazy_corlib`]) --
/// which is why it names its subject `assembly` rather than either shape. After it runs, the
/// subject's own [`load_assembly`] binds those references by name exactly as it would against an
/// eagerly-loaded corlib. A reference already materialized (its key is in `resolution.index`) or
/// naming a NON-corlib type is skipped, left to the ordinary load / the intrinsic fallback.
///
/// # `seeds` -- the references this walk cannot reach on its own
///
/// The walk follows what the subject's IL NAMES. A generic definition the subject instantiates is
/// named through a `MemberRef` whose parent is a `TypeSpec`, which resolves to no corlib type by
/// name, so the definition is invisible here -- and the monomorphizer then COPIES that definition's
/// bodies out of `corlib` directly, bringing tokens for callees nothing materialized.
///
/// **MEASURED, by the tier-equivalence gate rather than by inspection**: with `List<T>` in the
/// corlib, the eager tier answered 42 and this one answered `UnresolvedCall`, because
/// `ArgumentOutOfRangeException::.ctor` and `ObjectArrayEnumerator::.ctor` are named only by
/// `List<T>`'s own bodies. Seeding each definition's methods here is what puts their transitive
/// closure in -- `materialize_corlib_method_row` already pushes a body's callees, so nothing new
/// walks; the set just starts in the right place. A generic METHOD of the corlib is the same case: the
/// program names it through a `MethodSpec`, and a copy of its body runs.
fn materialize_corlib_refs<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    assembly: &Assembly,
    corlib: &SourceAssembly<'c>,
    seeds: &Seeds,
    submission: Option<u8>,
) {
    let mut seen: BTreeSet<Token> = BTreeSet::new();
    let mut type_tokens: Vec<Token> = Vec::new();
    let mut needs_string_type = false;
    let mut signature_types = SignatureTypes::default();
    let mut walk = CorlibWalk {
        worklist: Vec::new(),
        memberrefs: BTreeSet::new(),
        dispatch: DispatchKeys {
            wanted: core::mem::take(&mut resolution.dispatch_keys),
            fresh: Vec::new(),
        },
        tokens: BodyTokens::default(),
        reads_object_types: false,
    };
    #[cfg(feature = "reflection")]
    let mut library_rows = LibraryRows::new(assembly, corlib);
    for type_def in assembly.type_defs() {
        signature_types.add(assembly, type_def.extends());
        #[cfg(feature = "reflection")]
        resolution.reflected.add_declared(&mut library_rows, &type_def, submission);
        for method in type_def.methods() {
            let Some(body) = assembly.body_that_runs(type_def.name(), &method) else {
                continue;
            };
            #[cfg(feature = "reflection")]
            for (position, instruction) in body.code.iter().enumerate() {
                if let (Opcode::Ldtoken, Operand::Token(token)) = (instruction.opcode, &instruction.operand) {
                    if token.table() == TYPE_REF {
                        let asks = typeof_can_ask(assembly, &body.code, position);
                        resolution.reflected.add_typeof(&mut library_rows, *token, asks);
                    }
                }
            }
            for instruction in body.code.iter() {
                let Operand::Token(token) = &instruction.operand else {
                    continue;
                };
                signature_types.add(assembly, *token);
                match reaches(instruction.opcode) {
                    Reaches::Member => {
                        if token.table() == MEMBER_REF && seen.insert(*token) {
                            enqueue_corlib_ref(resolution, assembly, corlib, *token, &mut walk.worklist);
                        } else if token.table() == METHOD_SPEC && seen.insert(*token) {
                            enqueue_recognized_generic_overload(
                                resolution,
                                assembly,
                                corlib,
                                *token,
                                &mut walk.worklist,
                            );
                        }
                    }
                    Reaches::Type => {
                        if seen.insert(*token) {
                            type_tokens.push(*token);
                        }
                    }
                    Reaches::Field => {
                        if token.table() == MEMBER_REF && seen.insert(*token) {
                            if let Some(parent) =
                                assembly.member_ref(token.row()).map(|member| member.parent())
                            {
                                if seen.insert(parent) {
                                    type_tokens.push(parent);
                                }
                            }
                        }
                    }
                    Reaches::Text => needs_string_type = true,
                    Reaches::Nothing => {}
                }
                if matches!(instruction.opcode, Opcode::Callvirt | Opcode::Ldvirtftn) {
                    if let Some(key) = callvirt_key(assembly, *token) {
                        if let Some(member) = interface_member_key(assembly, corlib, *token, &key) {
                            walk.dispatch.want(member);
                        }
                        walk.dispatch.want(key);
                    }
                }
            }
            #[cfg(feature = "exceptions")]
            for clause in body.handlers.iter() {
                if let EhKind::Catch(token) = clause.kind {
                    if seen.insert(token) {
                        type_tokens.push(token);
                    }
                }
            }
        }
    }
    if submission.is_some() {
        for type_def in assembly.type_defs() {
            type_tokens.extend(type_def.interfaces().filter(|interface| seen.insert(*interface)));
        }
    }
    if resolution.constructs {
        walk.worklist.extend(construction_rows(assembly, corlib, &signature_types));
    }
    if needs_string_type {
        materialize_intrinsic_type(
            module,
            resolution,
            corlib,
            &mut walk,
            IntrinsicType::String,
        );
    }
    materialize_intrinsic_type(module, resolution, corlib, &mut walk, IntrinsicType::Array);
    #[cfg(feature = "reflection")]
    for full in attribute_types::dependencies(assembly, corlib) {
        let (namespace, name) = full.rsplit_once('.').unwrap_or(("", &full));
        let name = TypeName { namespace, name };
        if corlib_defines_type(corlib, name) {
            materialize_corlib_type(module, resolution, corlib, name, &mut walk);
        }
    }
    for name in signature_types.primitives {
        let name = TypeName { namespace: "System", name };
        if corlib_defines_type(corlib, name) {
            materialize_corlib_type(module, resolution, corlib, name, &mut walk);
        }
    }
    type_tokens.extend(signature_types.tokens.into_iter().filter(|named| seen.insert(*named)));
    for token in type_tokens {
        let Some(name) = assembly.type_token_name(token) else {
            continue;
        };
        if corlib_defines_type(corlib, name) {
            materialize_corlib_type(
                module,
                resolution,
                corlib,
                name,
                &mut walk,
            );
        }
    }
    {
        let mut bases: Vec<TypeName<'_>> = Vec::new();
        for type_def in assembly.type_defs() {
            if let Some(name) = assembly.type_token_name(type_def.extends()) {
                if corlib_defines_type(corlib, name) {
                    bases.push(name);
                }
            }
        }
        let mut index = 0;
        while let Some(&name) = bases.get(index) {
            index += 1;
            if bases[..index - 1]
                .iter()
                .any(|seen| seen.namespace == name.namespace && seen.name == name.name)
            {
                continue;
            }
            materialize_corlib_type(module, resolution, corlib, name, &mut walk);
            for type_def in corlib.type_defs() {
                let Some(defined) = type_def.name() else {
                    continue;
                };
                if defined.namespace != name.namespace || defined.name != name.name {
                    continue;
                }
                if let Some(base) = corlib.type_token_name(type_def.extends()) {
                    if corlib_defines_type(corlib, base) {
                        bases.push(base);
                    }
                }
                break;
            }
        }
    }
    seed_generic_definitions(module, resolution, corlib, &mut walk, seeds);
    drain_corlib_walk(module, resolution, corlib, walk);
}

/// The corlib methods behind the calls of `Activator.CreateInstance<T>()` that `assembly` can make, as `MethodDef`
/// rows: the bodies that every construction and every refusal copies ([`monomorphize::construct`]), and the constructor
/// of each corlib type that a signature of `assembly` names, `named`, because any of them can be the `T`.
fn construction_rows(assembly: &Assembly, corlib: &Assembly, named: &SignatureTypes) -> Vec<u32> {
    use monomorphize::construct::{public_constructor, templates};
    let object = TypeName { namespace: "System", name: "Object" };
    let names = named.tokens.iter().filter_map(|token| assembly.type_token_name(*token));
    let constructors = names
        .chain(named.primitives.contains(object.name).then_some(object))
        .filter_map(|name| corlib_type_def(corlib, name))
        .filter_map(|declared| public_constructor(corlib, declared.token().row()));
    templates(corlib)
        .into_iter()
        .chain(constructors.map(|(_, constructor)| constructor))
        .map(|method| method.rid())
        .collect()
}

/// Seeds `walk` with what the monomorphizer will copy out of `corlib`, generic definitions and generic methods, and with the
/// primitives among their type arguments: the seeding a program's walk does, and
/// each round of the corlib's plan after it.
fn seed_generic_definitions<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    corlib: &SourceAssembly<'c>,
    walk: &mut CorlibWalk,
    seeds: &Seeds,
) {
    walk.worklist.extend_from_slice(&seeds.methods);
    for name in &seeds.arguments {
        let name = TypeName { namespace: "System", name };
        if corlib_defines_type(corlib, name) {
            materialize_corlib_type(module, resolution, corlib, name, walk);
        }
    }
    for definition in &seeds.definitions {
        for type_def in corlib.type_defs() {
            let Some(name) = type_def.name() else {
                continue;
            };
            if full_type_name(name).as_str() != definition.as_str() {
                continue;
            }
            for method in type_def.methods() {
                walk.worklist.push(method.rid());
            }
            #[cfg(feature = "reflection")]
            resolution.reflected.add_definition(corlib, &type_def);
            break;
        }
    }
}

/// The corlib `MethodDef` rows and `TypeDef` rows the lazy tier has materialized so far, in table
/// order: the members whose names the corlib's plan is collected from.
#[cfg(feature = "generics")]
fn materialized_corlib_rows(
    module: &Module,
    resolution: &CorlibResolution,
    corlib: &Assembly<'_>,
) -> (Vec<u32>, Vec<u32>) {
    let materialized: BTreeSet<(&str, &str)> = resolution
        .corlib_types
        .iter()
        .map(|(namespace, name)| (namespace.as_str(), name.as_str()))
        .collect();
    let mut methods = Vec::new();
    let mut types = Vec::new();
    for type_def in corlib.type_defs() {
        if type_def
            .name()
            .is_some_and(|name| materialized.contains(&(name.namespace, name.name)))
        {
            types.push(type_def.token().row());
        }
        for method in type_def.methods() {
            if module.resolve(LAZY_CORLIB_ASM, Token::new(METHOD_DEF, method.rid())).is_some() {
                methods.push(method.rid());
            }
        }
    }
    (methods, types)
}

/// Drains `walk`: materializes each corlib method on its worklist and everything that method
/// reaches, tops up the dispatch maps until neither step produces anything new, then binds what the
/// materialized bodies name. The tail every seeding of the walk shares.
fn drain_corlib_walk<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    corlib: &SourceAssembly<'c>,
    mut walk: CorlibWalk,
) {
    let mut cursor = 0;
    loop {
        while cursor < walk.worklist.len() {
            let row = walk.worklist[cursor];
            cursor += 1;
            materialize_corlib_method_row(
                module,
                resolution,
                corlib,
                row,
                &mut walk,
            );
        }
        if walk.reads_object_types && !resolution.raised_exceptions {
            resolution.raised_exceptions = true;
            for chain in lamella_cil_runtime::RAISED_EXCEPTIONS {
                let Some((namespace, name)) = chain.first().and_then(|full| full.rsplit_once('.')) else {
                    continue;
                };
                let name = TypeName { namespace, name };
                if corlib_defines_type(corlib, name) {
                    materialize_corlib_type(module, resolution, corlib, name, &mut walk);
                }
            }
            continue;
        }
        #[cfg(feature = "reflection")]
        if materialize_reflected(module, resolution, corlib, &mut walk) {
            continue;
        }
        let fresh = core::mem::take(&mut walk.dispatch.fresh);
        if fresh.is_empty() {
            break;
        }
        top_up_corlib_dispatch_maps(
            module,
            resolution,
            corlib,
            &fresh,
            &mut walk,
        );
        if cursor >= walk.worklist.len() && walk.dispatch.fresh.is_empty() {
            break;
        }
    }
    resolution.dispatch_keys = core::mem::take(&mut walk.dispatch.wanted);
    bind_bcl_calls(
        corlib,
        module,
        LAZY_CORLIB_ASM,
        &resolution.index,
        &resolution.type_index,
        true,
        &walk.memberrefs,
    );
    bind_materialized_body_tokens(module, resolution, corlib, &walk.tokens);
    #[cfg(feature = "reflection")]
    record_reflected(module, resolution, corlib);
}

/// Materializes, on the lazy tier, what every corlib generic definition the monomorphizer COPIED
/// reaches, as [`materialize_corlib_refs`] does for the definitions the program itself instantiates.
///
/// That seed holds only the definitions the program names. The monomorphizer then instantiates more
/// inside the corlib's own bodies -- `Dictionary`'s `Keys` makes a `KeyCollection` the program never
/// names -- and copies their bodies too. A copy keeps every token its substitution does not rewrite,
/// an `ldstr` or a call to a non-generic member among them, and relies on the binding the ordinary
/// load gave it. The eager tier loaded the corlib whole; this tier had walked none of those bodies,
/// so the copy trapped `UnresolvedString` at its first message and `UnresolvedCall` at the
/// constructor after it.
#[cfg(feature = "generics")]
fn materialize_copied_corlib_definitions<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    corlib: &SourceAssembly<'c>,
    lowering: &monomorphize::Lowering,
) {
    let own = |&&(asm, _): &&(u8, u32)| asm == LAZY_CORLIB_ASM;
    let definitions = lowering.copied_definitions.iter().filter(own);
    let definitions = definitions.filter_map(|&(_, def_row)| corlib.type_def(def_row));
    let mut methods: Vec<u32> = lowering.copied_methods.iter().filter(own).map(|&(_, row)| row).collect();
    for type_def in definitions {
        methods.extend(type_def.methods().map(|method| method.rid()));
    }
    materialize_corlib_rows(module, resolution, corlib, methods);
}

/// Materializes the corlib methods at `rows` and everything that they reach.
fn materialize_corlib_rows<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    corlib: &SourceAssembly<'c>,
    rows: impl IntoIterator<Item = u32>,
) {
    let walk = CorlibWalk {
        worklist: rows.into_iter().collect(),
        memberrefs: BTreeSet::new(),
        dispatch: DispatchKeys {
            wanted: core::mem::take(&mut resolution.dispatch_keys),
            fresh: Vec::new(),
        },
        tokens: BodyTokens::default(),
        reads_object_types: false,
    };
    drain_corlib_walk(module, resolution, corlib, walk);
}

/// Runs the SHARED per-assembly binder passes over the tokens the materialized corlib bodies use.
///
/// These are the same functions [`load_assembly`] calls after walking an assembly whole; the only
/// difference is that the sets cover the bodies this pass brought in rather than every body in the
/// corlib. Each pass answers a question the interpreter asks at RUN time about a token -- what
/// element kind this `newarr` produces, what primitive that `box` carries, whether this `isinst`
/// names a value type, where an array initializer's bytes live -- and an unanswered one does not
/// trap. It yields a plausible wrong answer some distance from its cause, which is why these are run
/// rather than reimplemented.
fn bind_materialized_body_tokens<'c>(
    module: &mut Module,
    resolution: &CorlibResolution,
    corlib: &SourceAssembly<'c>,
    tokens: &BodyTokens,
) {
    bind_strings(corlib, module, LAZY_CORLIB_ASM, &tokens.strings);
    bind_array_defaults(
        corlib,
        module,
        LAZY_CORLIB_ASM,
        &resolution.type_index,
        &resolution.field_index.enum_zeros,
        &tokens.newarr,
    );
    bind_box_primitives(corlib, module, LAZY_CORLIB_ASM, &tokens.boxes);
    bind_generic_calls(corlib, module, LAZY_CORLIB_ASM, &resolution.index, &tokens.generic_calls);
    mark_value_type_ctors(module, LAZY_CORLIB_ASM, &tokens.newobj, &tokens.value_type_methods);
    bind_field_rva_data(corlib, module, LAZY_CORLIB_ASM, &tokens.ldtoken_fields);
    bind_type_names(
        corlib,
        module,
        LAZY_CORLIB_ASM,
        &resolution.type_index,
        &tokens.ldtoken_types,
    );
    classify_type_test_tokens(
        corlib,
        module,
        LAZY_CORLIB_ASM,
        &resolution.type_index,
        &tokens.type_tests,
    );
    bind_type_sizes(corlib, module, LAZY_CORLIB_ASM, &tokens.value_types, &tokens.sizeofs);
}

/// The dispatch signature key of a `callvirt` / `ldvirtftn` site in `assembly` -- the same encoding
/// [`bind_call_targets`] binds to the site and [`resolve_callvirt`](lamella_cil_runtime) looks up in
/// the runtime type's map, so the two agree by construction.
fn callvirt_key(assembly: &Assembly, token: Token) -> Option<String> {
    let (name, params, arity) = match token.table() {
        MEMBER_REF => {
            let member = assembly.member_ref(token.row())?;
            let name: String = member.name()?.into();
            let signature = member.method_signature();
            let arity = signature
                .as_ref()
                .map_or(0, |signature| signature.generic_param_count);
            let params = signature.map(|signature| signature.parameters).unwrap_or_default();
            (name, params, arity)
        }
        _ => return None,
    };
    Some(sig_encode(assembly, &name, &params, arity, &[]))
}

/// The key by which a call of the corlib interface member `token` names wants that member, where `key` is the member's
/// [`callvirt_key`]: the interface's name beside its signature. `None` for a call of any other method.
///
/// A class implements an interface member explicitly (ECMA-335 6th ed II.22.27) with a private method under a name of
/// its own, so a signature alone cannot lead to it. And a call of some other type's `Add` must not bring in the `Add`
/// that every list implements.
fn interface_member_key(assembly: &Assembly, corlib: &Assembly, token: Token, key: &str) -> Option<String> {
    let interface = match token.table() {
        METHOD_DEF => assembly.method_def_owner(token).filter(|owner| owner.is_interface())?.name()?,
        MEMBER_REF => {
            let named = assembly.type_token_name(assembly.member_ref(token.row())?.parent())?;
            corlib_type_def(corlib, named).filter(|owner| owner.is_interface())?.name()?
        }
        _ => return None,
    };
    Some(interface_key(interface, key))
}

/// The dispatch key that wants the member of `interface` whose signature key is `key`.
fn interface_key(interface: TypeName<'_>, key: &str) -> String {
    alloc::format!("::{}.{key}", type_name_key(interface))
}

/// The corlib's definition of the type `name` names.
fn corlib_type_def<'c>(corlib: &Assembly<'c>, name: TypeName<'_>) -> Option<TypeDef<'c>> {
    corlib
        .type_defs()
        .find(|type_def| type_def.name().is_some_and(|n| n.namespace == name.namespace && n.name == name.name))
}

/// Materializes each method by which the corlib type `name` implements explicitly an interface member among `wanted`.
///
/// Only the body is brought in. The last step of the load ([`settle`]) records the call sites that reach it once the assemblies
/// are loaded, for this type and for every type that inherits the implementation.
fn materialize_corlib_explicit_bodies<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    corlib: &SourceAssembly<'c>,
    name: TypeName<'_>,
    walk: &mut CorlibWalk,
    wanted: &BTreeSet<String>,
) {
    if wanted.is_empty() {
        return;
    }
    let Some(type_def) = corlib_type_def(corlib, name) else {
        return;
    };
    for (body, declaration) in type_def.method_impls() {
        if body.table() != METHOD_DEF {
            continue;
        }
        let is_wanted = signature_key(corlib, declaration).is_some_and(|key| {
            match interface_member_key(corlib, corlib, declaration, &key) {
                Some(member) => wanted.contains(&member),
                None => wanted.contains(&key),
            }
        });
        if is_wanted {
            materialize_corlib_method_row(module, resolution, corlib, body.row(), walk);
        }
    }
    if (name.namespace, name.name) == ("System", "Array") {
        materialize_array_interface_methods(module, resolution, corlib, &type_def, walk, wanted);
    }
}

/// Materializes each ordinary method by which `array`, the library's `System.Array`, answers a member among `wanted` of
/// an interface it does not implement, and records it for the calls that name the member.
///
/// Every array can be held as each of [`ARRAY_INTERFACES`], whatever the library's `Array` declares. The library of the
/// smallest tier declares only `ICloneable`. Its `GetEnumerator` implements nothing, so it is not virtual, and neither
/// the dispatch map nor an explicit implementation leads to it.
fn materialize_array_interface_methods<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    corlib: &SourceAssembly<'c>,
    array: &TypeDef<'c>,
    walk: &mut CorlibWalk,
    wanted: &BTreeSet<String>,
) {
    let mut found: BTreeMap<String, MethodId> = BTreeMap::new();
    for method in array.methods() {
        // A public instance method that is not virtual.
        if method.flags() & (0x0007 | 0x0010 | METHOD_VIRTUAL) != 0x0006 {
            continue;
        }
        let Some(key) = signature_key(corlib, method.token()) else {
            continue;
        };
        if !ARRAY_INTERFACES.iter().any(|interface| wanted.contains(&interface_key(*interface, &key))) {
            continue;
        }
        materialize_corlib_method_row(module, resolution, corlib, method.rid(), walk);
        if let Some(id) = module.resolve(LAZY_CORLIB_ASM, method.token()) {
            found.insert(key, id);
        }
    }
    let name = TypeName { namespace: "System", name: "Array" };
    if let (false, Some(&type_id)) = (found.is_empty(), resolution.type_index.get(&type_name_key(name))) {
        found.extend(module.sig_method_keys_nonvirtual(type_id));
        module.set_sig_methods_nonvirtual(type_id, found);
    }
}

/// The dispatch signature key of the method `token` names, a definition or a reference: [`callvirt_key`] for either.
fn signature_key(assembly: &Assembly, token: Token) -> Option<String> {
    if token.table() != METHOD_DEF {
        return callvirt_key(assembly, token);
    }
    let method = assembly.method(token.row())?;
    let signature = method.signature()?;
    Some(sig_encode(assembly, method.name()?, &signature.parameters, signature.generic_param_count, &[]))
}

/// Adds `fresh` keys to the dispatch map of every corlib type materialized so far. A type is
/// materialized with the keys known AT THAT MOMENT, so without this a submission that first
/// dispatches `Equals` on an `object` boxed several submissions ago would find the box's type
/// carrying the map it was born with -- and miss, silently, exactly as if the type had never been
/// materialized at all.
fn top_up_corlib_dispatch_maps<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    corlib: &SourceAssembly<'c>,
    fresh: &[String],
    walk: &mut CorlibWalk,
) {
    let wanted: BTreeSet<String> = fresh.iter().cloned().collect();
    let types = resolution.corlib_types.clone();
    for (namespace, type_name) in types {
        let name = TypeName { namespace: &namespace, name: &type_name };
        let Some(&type_id) = resolution.type_index.get(&type_name_key(name)) else {
            continue;
        };
        let added = materialize_corlib_sig_methods(
            module,
            resolution,
            corlib,
            name,
            walk,
            &wanted,
        );
        for (key, method) in added {
            module.add_sig_method(type_id, &key, method);
        }
        materialize_corlib_explicit_bodies(module, resolution, corlib, name, walk, &wanted);
    }
}

/// Whether `corlib` DEFINES a type by this name -- the guard on materializing a type the delta names
/// by token, so a delta's own declared type (which resolves in the delta, not the corlib) is not
/// registered as a corlib type and indexed under its name.
fn corlib_defines_type(corlib: &Assembly, name: TypeName<'_>) -> bool {
    corlib_type_def(corlib, name).is_some()
}

/// If `token` (a `MemberRef` in `assembly`) names a corlib method not yet materialized, finds its
/// `MethodDef` row in `corlib` and pushes it onto `worklist`. A reference whose declaring type is not
/// in corlib, or already materialized, is ignored.
fn enqueue_corlib_ref(
    resolution: &CorlibResolution,
    assembly: &Assembly,
    corlib: &Assembly,
    token: Token,
    worklist: &mut Vec<u32>,
) {
    let Some((parent, method_name, key)) = member_ref_identity(assembly, token) else {
        return;
    };
    if resolution.index.contains_key(&key) {
        return;
    }
    if let Some(row) = find_corlib_method_row(corlib, parent.namespace, parent.name, method_name, &key)
    {
        worklist.push(row);
    }
}

/// Materializes the NON-GENERIC corlib overload that will serve an instantiated generic call, so
/// the lazy tier can bind it the way the eager tier does.
///
/// The counterpart of [`enqueue_corlib_ref`] for a `MethodSpec` operand, and it asks
/// [`recognized_generic_overload`] rather than repeating its rule -- the binder and this must agree
/// about which overload serves the call, or one tier binds and the other refuses.
fn enqueue_recognized_generic_overload(
    resolution: &CorlibResolution,
    assembly: &Assembly,
    corlib: &Assembly,
    token: Token,
    worklist: &mut Vec<u32>,
) {
    let Some((namespace, type_name, method_name, key)) = recognized_generic_overload(assembly, token)
    else {
        return;
    };
    if resolution.index.contains_key(&key) {
        return;
    }
    if let Some(row) = find_corlib_method_row(corlib, &namespace, &type_name, method_name, &key) {
        worklist.push(row);
    }
}

/// The declaring type, method name, and cross-assembly [`name_key`] of a method `MemberRef` in
/// `assembly` -- the identity by which the DEFINING assembly's `MethodDef` is matched, since the two
/// assemblies' tokens are unrelated. Shared by the walk that materializes such a reference and the
/// guardrail that reports one it could not, so the two ask about the same member.
fn member_ref_identity<'a>(
    assembly: &Assembly<'a>,
    token: Token,
) -> Option<(TypeName<'a>, &'a str, String)> {
    let member = assembly.member_ref(token.row())?;
    let method_name = member.name()?;
    let parent = assembly.type_token_name(member.parent())?;
    let signature = member.method_signature();
    let params: Vec<SigType> = signature
        .as_ref()
        .map(|sig| sig.parameters.clone())
        .unwrap_or_default();
    let key = name_key(
        assembly,
        parent.namespace,
        parent.name,
        method_name,
        signature.as_ref().map_or(0, |sig| sig.generic_param_count),
        &params,
        signature.as_ref().map(|sig| &sig.return_type),
    );
    Some((parent, method_name, key))
}

/// Whether `defining` -- the corlib, or a library loaded beside it -- declares the member this
/// `MemberRef` names as an ABSTRACT or INTERFACE method: present, but with no IL body and no
/// `[RuntimeProvided]` marking either. A library's abstract members are the same case:
/// `I2cDevice.Write` is abstract in `System.Device.Gpio`, and a call to it dispatches through the
/// device the program holds.
///
/// Such a token is unbound after loading and that is CORRECT -- there is nothing to bind. The eager
/// loader leaves it unbound too, and a `callvirt` on it reaches the implementation through the
/// receiver's runtime type (`System.IDisposable::Dispose` at the end of a `foreach` is the everyday
/// case). It has to be told apart from a member the resident corlib genuinely LACKS, and from a
/// `[RuntimeProvided]` seam whose intrinsic this build gated out -- both of those are real misses
/// that will trap at run, and both keep a body-less declaration or none at all.
fn declares_abstract(defining: &Assembly, assembly: &Assembly, token: Token) -> bool {
    let Some((parent, method_name, key)) = member_ref_identity(assembly, token) else {
        return false;
    };
    let Some(row) = find_corlib_method_row(defining, parent.namespace, parent.name, method_name, &key)
    else {
        return false;
    };
    let mut method_row: u32 = 0;
    for type_def in defining.type_defs() {
        for method in type_def.methods() {
            method_row += 1;
            if method_row != row {
                continue;
            }
            let runtime_supplied = method.is_runtime_impl()
                || has_runtime_provided_attribute(defining, Token::new(METHOD_DEF, row));
            return method.body().is_none() && !runtime_supplied;
        }
    }
    false
}

/// Scans `corlib` for the `MethodDef` row of `namespace.type_name::method` whose stable [`name_key`]
/// (encoded against corlib) equals `key` (encoded against the referencing assembly) -- an O(n) scan,
/// human-REPL-paced-fine, that a baked sorted name index later turns into a binary search. Returns
/// the global `MethodDef` row (the token row) so the caller can materialize it.
fn find_corlib_method_row(
    corlib: &Assembly,
    namespace: &str,
    type_name: &str,
    method: &str,
    key: &str,
) -> Option<u32> {
    let mut method_row: u32 = 0;
    for type_def in corlib.type_defs() {
        let matches_type = type_def
            .name()
            .is_some_and(|name| name.namespace == namespace && name.name == type_name);
        for candidate in type_def.methods() {
            method_row += 1;
            if !matches_type || candidate.name() != Some(method) {
                continue;
            }
            let signature = candidate.signature();
            let params: Vec<SigType> = signature
                .as_ref()
                .map(|sig| sig.parameters.clone())
                .unwrap_or_default();
            let candidate_key = name_key(
                corlib,
                namespace,
                type_name,
                method,
                signature.as_ref().map_or(0, |sig| sig.generic_param_count),
                &params,
                signature.as_ref().map(|sig| &sig.return_type),
            );
            if candidate_key == *key {
                return Some(method_row);
            }
        }
    }
    None
}

/// Resolves a MemberRef in a materialized corlib body to the corlib `MethodDef` row it names, so a
/// managed sibling accessor / helper materializes in turn. `None` when the target is not a corlib
/// method -- a `[RuntimeProvided]` accessor still binds via the intrinsic fallback in
/// [`bind_bcl_calls`], so it needs no materialized row.
fn corlib_memberref_target_row(corlib: &Assembly, token: Token) -> Option<u32> {
    let member = corlib.member_ref(token.row())?;
    let method_name = member.name()?;
    let parent = corlib.type_token_name(member.parent())?;
    let signature = member.method_signature();
    let params: Vec<SigType> = signature
        .as_ref()
        .map(|sig| sig.parameters.clone())
        .unwrap_or_default();
    let key = name_key(
        corlib,
        parent.namespace,
        parent.name,
        method_name,
        signature.as_ref().map_or(0, |sig| sig.generic_param_count),
        &params,
        signature.as_ref().map(|sig| &sig.return_type),
    );
    find_corlib_method_row(corlib, parent.namespace, parent.name, method_name, &key)
}

/// Materializes the corlib `MethodDef` at `method_row` into the module under [`LAZY_CORLIB_ASM`]:
/// its declaring type, then the method itself (an intrinsic if `[RuntimeProvided]`, else its managed
/// IL body borrowed from `corlib`), binding its def token and recording it in `resolution.index` so
/// both its own call sites and the referencing assembly resolve to it. A managed body's own corlib
/// callees (further `MethodDef` calls) are pushed onto `worklist` for transitive materialization.
/// Idempotent: a row whose token is already bound returns immediately.
fn materialize_corlib_method_row<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    corlib: &SourceAssembly<'c>,
    method_row: u32,
    walk: &mut CorlibWalk,
) {
    let token = Token::new(METHOD_DEF, method_row);
    if module.resolve(LAZY_CORLIB_ASM, token).is_some() {
        return;
    }
    let mut row: u32 = 0;
    for type_def in corlib.type_defs() {
        let declaring = type_def.name();
        for method in type_def.methods() {
            row += 1;
            if row != method_row {
                continue;
            }
            let Some(declaring) = declaring else {
                return;
            };
            if type_def.is_value_type() && !is_special_reference_base(Some(declaring)) {
                walk.tokens.value_type_methods.insert(method_row);
            }
            let name: String = method.name().unwrap_or("").into();
            let signature = method.signature();
            let return_type = signature.as_ref().map(|sig| sig.return_type.clone());
            let params: Vec<SigType> = signature
                .as_ref()
                .map(|sig| sig.parameters.clone())
                .unwrap_or_default();
            let key = name_key(
                corlib,
                declaring.namespace,
                declaring.name,
                &name,
                signature.as_ref().map_or(0, |sig| sig.generic_param_count),
                &params,
                return_type.as_ref(),
            );
            let type_id = materialize_corlib_type(
                module,
                resolution,
                corlib,
                declaring,
                walk,
            );

            if is_delegate_type(corlib, type_def.extends()) {
                if name == ".ctor" {
                    module.mark_delegate_ctor(LAZY_CORLIB_ASM, token, Some(type_id));
                } else if name == "Invoke" {
                    let count = u16::try_from(params.len()).unwrap_or(u16::MAX);
                    module.mark_delegate_invoke(LAZY_CORLIB_ASM, token, count);
                }
            }

            let runtime_supplied = method.is_runtime_impl()
                || has_runtime_provided_attribute(corlib, token)
                || intrinsic_by_name(declaring, &name);
            let intrinsic = runtime_supplied
                .then(|| {
                    bcl_intrinsic(declaring.namespace, declaring.name, &name, signature.as_ref())
                })
                .flatten();

            if let Some((func, intr_id)) = intrinsic {
                walk.reads_object_types |=
                    intr_id == lamella_cil_runtime::intrinsic_registry::intrinsic_id("object_get_type");
                let id = module.add_intrinsic(LAZY_CORLIB_ASM, func, intr_id, arg_count(&method));
                if !method.is_static() {
                    module.mark_takes_this(id);
                }
                module.bind_token(LAZY_CORLIB_ASM, token, id);
                module.set_method_type(id, type_id);
                resolution.index.insert(key, id);
                #[cfg(feature = "reflection")]
                {
                    use lamella_cil_runtime::intrinsic_registry::{ASSEMBLY_VALUE_PRODUCERS, MODULE_VALUE_PRODUCERS};
                    resolution.reflected.note_intrinsic(intr_id);
                    let name = if ASSEMBLY_VALUE_PRODUCERS.contains(&intr_id) {
                        if module.assembly_name(LAZY_CORLIB_ASM).is_none() {
                            module.bind_assembly_name(LAZY_CORLIB_ASM, assembly_display_name(corlib));
                        }
                        Some("RuntimeAssembly")
                    } else if MODULE_VALUE_PRODUCERS.contains(&intr_id) {
                        record_module_name(module, LAZY_CORLIB_ASM, corlib);
                        Some("Module")
                    } else {
                        None
                    };
                    let class = name.map(|name| TypeName { namespace: "System.Reflection", name });
                    if let Some(class) = class.filter(|class| corlib_defines_type(corlib, *class)) {
                        materialize_corlib_type(module, resolution, corlib, class, walk);
                    }
                }
                return;
            }

            let Some((_, raw_il)) = method.body_and_bytes() else {
                bind_pinvoke_target(corlib, module, LAZY_CORLIB_ASM, token, &method);
                return;
            };
            let id = module.add_method(LAZY_CORLIB_ASM, flash_cil(raw_il), arg_count(&method));
            if !method.is_static() {
                module.mark_takes_this(id);
            }
            if is_interlocked_type(&type_def) {
                module.mark_uninterrupted(id);
            }
            if initializes_its_class(&type_def, &method) {
                module.mark_initializes_class(id);
            }
            let types = TypeSource { assembly: corlib, asm: LAZY_CORLIB_ASM, type_offset: None, type_index: None, references: &[] };
            record_slot_kinds(module, id, LAZY_CORLIB_ASM, &method, this_is_managed_pointer(&type_def), SlotGenerics::default(), Some(types));
            module.bind_token(LAZY_CORLIB_ASM, token, id);
            module.set_method_type(id, type_id);
            if is_finalizer_reset(&type_def, &method) {
                module.bind_finalizer_reset(id);
            }
            if is_task_dispatch(&type_def, &method) {
                module.bind_task_dispatch(id);
            }
            if is_task_invoke(&type_def, &method) {
                module.bind_task_invoke(id);
            }
            if is_task_run_put_off(&type_def, &method) {
                module.bind_task_run_put_off(id);
            }
            if is_task_taken_over(&type_def, &method) {
                module.bind_task_taken_over(id);
            }
            resolution.index.insert(key, id);

            if let Some(body) = method.body() {
                for instruction in body.code.iter() {
                    let Operand::Token(operand) = &instruction.operand else {
                        continue;
                    };
                    collect_body_tokens(&mut walk.tokens, instruction.opcode, *operand);
                    match reaches(instruction.opcode) {
                        Reaches::Member => {}
                        Reaches::Type => {
                            materialize_corlib_type_token(
                                module,
                                resolution,
                                corlib,
                                *operand,
                                walk,
                            );
                            continue;
                        }
                        Reaches::Field => {
                            if let Some(declaring) = corlib_type_of_field_row(corlib, *operand) {
                                let declaring =
                                    TypeName { namespace: &declaring.0, name: &declaring.1 };
                                materialize_corlib_type(
                                    module,
                                    resolution,
                                    corlib,
                                    declaring,
                                    walk,
                                );
                            }
                            continue;
                        }
                        Reaches::Text => {
                            materialize_intrinsic_type(
                                module,
                                resolution,
                                corlib,
                                walk,
                                IntrinsicType::String,
                            );
                            continue;
                        }
                        Reaches::Nothing => continue,
                    }
                    match operand.table() {
                        METHOD_DEF => walk.worklist.push(operand.row()),
                        MEMBER_REF => {
                            walk.memberrefs.insert(*operand);
                            if let Some(row) = corlib_memberref_target_row(corlib, *operand) {
                                walk.worklist.push(row);
                            }
                        }
                        _ => {}
                    }
                    if matches!(instruction.opcode, Opcode::Callvirt | Opcode::Ldvirtftn) {
                        let target = match operand.table() {
                            MEMBER_REF => corlib.member_ref(operand.row()).map(|member| {
                                let target_name: String = member.name().unwrap_or("").into();
                                let signature = member.method_signature();
                                let arity =
                                    signature.as_ref().map_or(0, |sig| sig.generic_param_count);
                                let params =
                                    signature.map(|sig| sig.parameters).unwrap_or_default();
                                (target_name, params, arity)
                            }),
                            METHOD_DEF => corlib_method_name_params(corlib, operand.row()),
                            _ => None,
                        };
                        if let Some((target_name, params, arity)) = target {
                            let key = sig_encode(corlib, &target_name, &params, arity, &[]);
                            let argc = u16::try_from(params.len() + 1).unwrap_or(u16::MAX);
                            module.bind_call_target(LAZY_CORLIB_ASM, *operand, key.clone(), argc);
                            if let Some(member) = interface_member_key(corlib, corlib, *operand, &key) {
                                walk.dispatch.want(member);
                            }
                            walk.dispatch.want(key);
                        }
                    }
                }
            }
            #[cfg(feature = "exceptions")]
            if let Some(body) = method.body() {
                for clause in body.handlers.iter() {
                    if let EhKind::Catch(catch_token) = clause.kind {
                        let tag = corlib.exception_tag(catch_token);
                        if tag != 0 {
                            module.bind_catch_type_tag(LAZY_CORLIB_ASM, catch_token, tag);
                        }
                        materialize_corlib_type_token(module, resolution, corlib, catch_token, walk);
                    }
                }
            }
            return;
        }
    }
}

/// Records what one instruction of a materialized corlib body will need bound, into the sets the
/// shared binder passes consume. This mirrors the collection the eager loader does over a whole
/// assembly, opcode for opcode, and exists so the two cannot drift.
fn collect_body_tokens(tokens: &mut BodyTokens, opcode: Opcode, operand: Token) {
    match opcode {
        Opcode::Ldstr => {
            tokens.strings.insert(operand);
        }
        Opcode::Call | Opcode::Callvirt | Opcode::Ldftn | Opcode::Ldvirtftn
            if operand.table() == METHOD_SPEC =>
        {
            tokens.generic_calls.insert(operand);
        }
        Opcode::Newobj => {
            tokens.newobj.insert(operand);
        }
        Opcode::Newarr => {
            tokens.newarr.insert(operand);
            tokens.type_tests.insert(operand);
        }
        Opcode::Ldtoken if operand.table() == FIELD => {
            tokens.ldtoken_fields.insert(operand);
        }
        Opcode::Ldtoken | Opcode::Constrained | Opcode::Initobj | Opcode::Mkrefany
        | Opcode::Refanyval
            if matches!(operand.table(), TYPE_DEF | TYPE_REF | TYPE_SPEC) =>
        {
            tokens.ldtoken_types.insert(operand);
            // Reflected handles can become array element types through Array.CreateInstance.
            tokens.type_tests.insert(operand);
        }
        Opcode::Box => {
            tokens.ldtoken_types.insert(operand);
            tokens.type_tests.insert(operand);
            tokens.boxes.insert(operand);
        }
        // Writable array addresses require the operand's identity just as casts do.
        Opcode::Castclass | Opcode::Isinst | Opcode::Unbox | Opcode::UnboxAny | Opcode::Ldelema => {
            tokens.type_tests.insert(operand);
        }
        Opcode::Sizeof => {
            tokens.sizeofs.insert(operand);
        }
        _ => {}
    }
}

/// Materializes the corlib type a TYPE token in a corlib body names, if this corlib defines it. A
/// `TypeSpec` (a constructed array type, say) names no single `TypeDef` and is skipped; so is a name
/// this corlib does not carry, exactly as on the referencing side.
fn materialize_corlib_type_token<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    corlib: &SourceAssembly<'c>,
    token: Token,
    walk: &mut CorlibWalk,
) {
    let Some(name) = corlib.type_token_name(token) else {
        return;
    };
    if resolution.type_index.contains_key(&type_name_key(name)) {
        return;
    }
    if corlib_defines_type(corlib, name) {
        materialize_corlib_type(module, resolution, corlib, name, walk);
    }
}

/// Materializes the corlib type behind an [`IntrinsicType`], so the module holds the canonical id
/// the recorded-type-id facility answers with.
///
fn materialize_intrinsic_type<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    corlib: &SourceAssembly<'c>,
    walk: &mut CorlibWalk,
    which: IntrinsicType,
) {
    let (namespace, type_name) = which.qualified_name();
    let name = TypeName { namespace, name: type_name };
    if resolution.type_index.contains_key(&type_name_key(name)) {
        return;
    }
    if corlib_defines_type(corlib, name) {
        materialize_corlib_type(module, resolution, corlib, name, walk);
    }
}

/// The (namespace, name) of the corlib type declaring the field `token` names -- a `FieldDef` by
/// global row, or a `MemberRef`'s parent. `None` when this corlib declares no such field.
fn corlib_type_of_field_row(corlib: &Assembly, token: Token) -> Option<(String, String)> {
    if token.table() == MEMBER_REF {
        let parent = corlib.member_ref(token.row())?.parent();
        let name = corlib.type_token_name(parent)?;
        return Some((name.namespace.into(), name.name.into()));
    }
    if token.table() != FIELD {
        return None;
    }
    let mut field_row: u32 = 0;
    for type_def in corlib.type_defs() {
        let declaring = type_def.name();
        for _ in type_def.fields() {
            field_row += 1;
            if field_row == token.row() {
                let declaring = declaring?;
                return Some((declaring.namespace.into(), declaring.name.into()));
            }
        }
    }
    None
}

/// Registers a corlib type in the session module the first time it is reached, returning its
/// [`crate::TypeId`]; a type already in `resolution.type_index` returns its existing id (interning
/// by name, so a corlib type is ONE session identity across every assembly that names it -- a
/// `string` from delta A and one from delta B share it). Records the canonical `System.String` id so
/// `ldstr` works.
fn materialize_corlib_type<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    corlib: &SourceAssembly<'c>,
    name: TypeName<'_>,
    walk: &mut CorlibWalk,
) -> TypeId {
    let key = type_name_key(name);
    if let Some(&type_id) = resolution.type_index.get(&key) {
        return type_id;
    }
    if !resolution.corlib_enums_indexed {
        resolution.corlib_enums_indexed = true;
        index_enum_zeros(corlib, &mut resolution.field_index.enum_zeros);
    }

    let mut field_row: u32 = 0;
    let mut type_row: u32 = 0;
    let mut found: Option<CorlibTypeDef> = None;
    for type_def in corlib.type_defs() {
        type_row += 1;
        let is_target = type_def
            .name()
            .is_some_and(|n| n.namespace == name.namespace && n.name == name.name);
        let mut own_instance = Vec::new();
        let mut own_static = Vec::new();
        let is_enum = is_target && is_enum_type(corlib, type_def.extends());
        if is_enum && has_flags_attribute(corlib, Token::new(TYPE_DEF, type_row)) {
            module.set_enum_flags(LAZY_CORLIB_ASM, Token::new(TYPE_DEF, type_row).0);
        }
        for field in type_def.fields() {
            field_row += 1;
            if !is_target {
                continue;
            }
            let token = Token::new(FIELD, field_row);
            if field.is_static() && field.is_literal() {
                if let (true, Some(member), Some(constant)) = (is_enum, field.name(), field.constant())
                {
                    let type_token = Token::new(TYPE_DEF, type_row).0;
                    if matches!(constant, ConstantValue::I8(_) | ConstantValue::U8(_)) {
                        module.set_enum_wide(LAZY_CORLIB_ASM, type_token);
                    }
                    if enum_constant_is_unsigned(&constant) {
                        module.set_enum_unsigned(LAZY_CORLIB_ASM, type_token);
                    }
                    module.set_enum_width(
                        LAZY_CORLIB_ASM,
                        type_token,
                        enum_constant_width(&constant),
                    );
                    if let Some(value) = constant_as_i64(constant) {
                        module.set_enum_constant(LAZY_CORLIB_ASM, type_token, value, member.into());
                    }
                }
                continue;
            }
            let default = default_field_value_of(
                corlib,
                field.signature(),
                &resolution.field_index.enum_zeros,
            );
            let entry = CorlibField {
                token,
                name: field.name().unwrap_or("").into(),
                pending_struct: pending_struct_field_type(&default, field.signature()),
                default,
            };
            if field.is_static() {
                own_static.push(entry);
            } else {
                own_instance.push(entry);
            }
        }
        if is_target {
            #[cfg(feature = "reflection")]
            record_reflect_type(
                corlib,
                module,
                LAZY_CORLIB_ASM,
                asm_key(LAZY_CORLIB_ASM, Token::new(TYPE_DEF, type_row).0),
                &type_def,
            );
            found = Some(CorlibTypeDef {
                extends: type_def.extends(),
                interfaces: type_def.interfaces().collect(),
                instance_fields: own_instance,
                static_fields: own_static,
            });
            break;
        }
    }

    let CorlibTypeDef {
        extends,
        interfaces,
        instance_fields: own_instance,
        static_fields: own_static,
    } = match found {
        Some(found) => found,
        None => {
            let type_id = module.add_type(Vec::new());
            module.bind_type_full_name(type_id, full_type_name(name));
            resolution.type_index.insert(key, type_id);
            return type_id;
        }
    };

    resolution.materializing.push(key.clone());

    let mut base_type: Option<TypeId> = None;
    let base_defaults: Vec<Value> = if extends.row() != 0 {
        if let Some(base) = corlib.type_token_name(extends).filter(|base| {
            resolution.type_index.contains_key(&type_name_key(*base)) || !resolution.is_materializing(*base)
        }) {
            let base_id = materialize_corlib_type(
                module,
                resolution,
                corlib,
                base,
                walk,
            );
            base_type = Some(base_id);
            module.type_field_defaults(base_id).unwrap_or_default()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let mut own_instance = own_instance;
    for index in 0..own_instance.len() {
        let Some(value_type) = own_instance[index].pending_struct else {
            continue;
        };
        let Some(field_type) =
            corlib.type_token_name(value_type).filter(|named| !resolution.is_materializing(*named))
        else {
            continue;
        };
        if !corlib_defines_type(corlib, field_type) {
            continue;
        }
        let field_type_id =
            materialize_corlib_type(module, resolution, corlib, field_type, walk);
        if let Some(fields) = module.type_field_defaults(field_type_id) {
            own_instance[index].default = Value::Struct(fields.into_boxed_slice());
            own_instance[index].pending_struct = None;
        }
    }
    let base_count = base_defaults.len();
    let mut full = base_defaults;
    full.extend(own_instance.iter().map(|field| field.default.clone()));

    let type_id = module.add_type(full);
    record_intrinsic_type(module, name.namespace, name.name, type_id);
    let own_token = Token::new(TYPE_DEF, type_row);
    if let Some(full_name) = corlib.type_full_name(own_token) {
        module.bind_type_full_name(type_id, full_name);
    }
    module.bind_type_token(LAZY_CORLIB_ASM, own_token, type_id);
    module.bind_type_name(LAZY_CORLIB_ASM, own_token, name.name.into());
    // A reflected Type exposes its defining handle even when only a TypeRef occurs in IL.
    // Keep primitive/enum zeroes; named cast shapes follow the existing type identity.
    walk.tokens.newarr.insert(own_token);
    if !matches!(
        cast_elem_of_name(LAZY_CORLIB_ASM, name.namespace, name.name, own_token),
        CastElem::Named(_)
    ) || is_array_base_name(name.namespace, name.name) {
        // A baked image carries array-base marks in its cast records.
        walk.tokens.type_tests.insert(own_token);
    }
    if name.namespace == "System" {
        match name.name {
            "Object" => module.mark_object_type_token(LAZY_CORLIB_ASM, own_token),
            "String" => module.mark_string_type_token(LAZY_CORLIB_ASM, own_token),
            _ => {}
        }
    }
    if let Some(kind) = primitive_value_kind(name.namespace, name.name) {
        module.set_primitive_type_token(LAZY_CORLIB_ASM, own_token, &kind);
    }
    module.set_type_base(type_id, base_type);
    // A type whose base is System.ValueType or System.Enum is a value type, but for System.Enum
    // itself, which extends System.ValueType and is a class (ECMA-335 6th ed II.10.1.3).
    let is_value_type = !is_special_reference_base(Some(name))
        && corlib.type_token_name(extends).is_some_and(|base| {
            base.namespace == "System" && (base.name == "ValueType" || base.name == "Enum")
        });
    module.set_type_is_value_type(type_id, is_value_type);
    if let Some(type_def) = corlib.type_def(type_row) {
        let value_type_id = |token: Token| {
            let named = corlib.type_token_name(token)?;
            resolution.type_index.get(&type_name_key(named)).copied()
        };
        record_type_field_offsets(module, &type_def, type_id, &value_type_id);
    }
    if is_value_type {
        walk.tokens.value_types.push(own_token);
    }
    resolution.type_index.insert(key, type_id);
    if let Some(full) = type_index_key(corlib, own_token) {
        resolution.type_index.insert(full, type_id);
    }
    for (index, field) in own_instance.iter().enumerate() {
        let slot = (base_count + index) as u32;
        module.bind_field(LAZY_CORLIB_ASM, field.token, slot);
        module.bind_field_type(LAZY_CORLIB_ASM, field.token, type_id);
        let key = field_name_key(name, &field.name);
        bind_runtime_field(module, &key, slot);
        resolution.field_index.instances.insert(key, slot);
    }
    let statics_start = module.static_field_count() as u32;
    for field in &own_static {
        let default = field
            .pending_struct
            .filter(|_| matches!(field.default, Value::Null))
            .and_then(|value_type| corlib.type_token_name(value_type))
            .filter(|named| !resolution.is_materializing(*named))
            .filter(|named| corlib_defines_type(corlib, *named))
            .map(|named| materialize_corlib_type(module, resolution, corlib, named, walk))
            .and_then(|field_type_id| module.type_field_defaults(field_type_id))
            .map_or_else(|| field.default.clone(), |fields| {
                Value::Struct(fields.into_boxed_slice())
            });
        module.bind_static_field(LAZY_CORLIB_ASM, field.token, default);
        if let Some(slot) = module.static_field_slot(LAZY_CORLIB_ASM, field.token) {
            resolution
                .field_index
                .statics
                .insert(field_name_key(name, &field.name), slot);
        }
    }
    module.bind_static_slot_range(statics_start, module.static_field_count() as u32, type_id);
    resolution.corlib_types.push((name.namespace.into(), name.name.into()));
    let implemented: Vec<TypeId> = interfaces
        .iter()
        .filter_map(|token| corlib.type_token_name(*token))
        .filter(|interface| corlib_defines_type(corlib, *interface))
        .map(|interface| {
            materialize_corlib_type(module, resolution, corlib, interface, walk)
        })
        .collect();
    if !implemented.is_empty() {
        module.set_type_interfaces(type_id, implemented);
    }
    if let Some(row) = corlib_named_method_row(corlib, name, ".cctor") {
        materialize_corlib_method_row(
            module,
            resolution,
            corlib,
            row,
            walk,
        );
        if let Some(id) = module.resolve(LAZY_CORLIB_ASM, Token::new(METHOD_DEF, row)) {
            module.add_static_ctor(id);
        } else {
            register_external_static_ctor(module, LAZY_CORLIB_ASM, Token::new(METHOD_DEF, row), type_id);
        }
    }
    let wanted = walk.dispatch.wanted.clone();
    let sig_methods = materialize_corlib_sig_methods(
        module,
        resolution,
        corlib,
        name,
        walk,
        &wanted,
    );
    if !sig_methods.is_empty() {
        module.set_sig_methods(type_id, sig_methods);
    }
    materialize_corlib_explicit_bodies(module, resolution, corlib, name, walk, &wanted);
    resolution.materializing.pop();
    if (name.namespace, name.name) == ("System", "Type") {
        materialize_intrinsic_type(module, resolution, corlib, walk, IntrinsicType::RuntimeType);
    }
    #[cfg(feature = "reflection")]
    if (name.namespace, name.name) == ("System.Reflection", "Assembly") {
        let runtime_assembly = TypeName { namespace: "System.Reflection", name: "RuntimeAssembly" };
        if corlib_defines_type(corlib, runtime_assembly) {
            materialize_corlib_type(module, resolution, corlib, runtime_assembly, walk);
        }
    }
    type_id
}

/// The global `MethodDef` row of `type_name`'s method called `method` (the same numbering
/// [`materialize_corlib_method_row`] uses), or `None` if the type declares none. Used for the
/// members no call site names -- a `.cctor`, which the runtime reaches through its type rather than
/// through a token in anybody's IL.
fn corlib_named_method_row(corlib: &Assembly, type_name: TypeName<'_>, method: &str) -> Option<u32> {
    let mut method_row: u32 = 0;
    for type_def in corlib.type_defs() {
        let is_target = type_def
            .name()
            .is_some_and(|n| n.namespace == type_name.namespace && n.name == type_name.name);
        for candidate in type_def.methods() {
            method_row += 1;
            if is_target && candidate.name() == Some(method) {
                return Some(method_row);
            }
        }
        if is_target {
            return None;
        }
    }
    None
}

/// The declared name + parameter types of the corlib method at global `row` (the same numbering
/// [`materialize_corlib_method_row`] uses), for building a `callvirt` target's signature key.
fn corlib_method_name_params(corlib: &Assembly, row: u32) -> Option<(String, Vec<SigType>, u32)> {
    let mut method_row: u32 = 0;
    for type_def in corlib.type_defs() {
        for method in type_def.methods() {
            method_row += 1;
            if method_row != row {
                continue;
            }
            let name: String = method.name().unwrap_or("").into();
            let signature = method.signature();
            let params: Vec<SigType> = signature
                .as_ref()
                .map(|signature| signature.parameters.clone())
                .unwrap_or_default();
            let arity = signature.as_ref().map_or(0, |signature| signature.generic_param_count);
            return Some((name, params, arity));
        }
    }
    None
}

/// The virtual-dispatch signature map for a materialized corlib type: every virtual method reachable
/// on it, walking `name`'s base chain with the MOST-DERIVED declaration winning each signature.
///
/// `callvirt` needs this because a call site compiled against a BASE declaration must still reach the
/// derived override at run time. C# lowers `sb.ToString()` inside a corlib body to a call on
/// `System.Object::ToString`, and [`resolve_callvirt`](lamella_cil_runtime) tries, in order: an
/// explicit `MethodImpl`, then the static target's VTABLE SLOT, then this signature map. The lazy
/// tier binds no vtable slots (only the eager `build_vtables` calls `bind_method_slot`), so the slot
/// branch is skipped and the signature map is the path taken. Without it the call falls through to
/// the static target -- the `Object::ToString` intrinsic, which renders the declaring type's NAME --
/// so `"hello".ToUpper()` returned `"System.Text.StringBuilder"` instead of the built string. That
/// made LAZY disagree with EAGER (which builds real vtables), breaking the observational invariant,
/// and it failed SILENTLY rather than trapping.
fn materialize_corlib_sig_methods<'c>(
    module: &mut Module,
    resolution: &mut CorlibResolution,
    corlib: &SourceAssembly<'c>,
    name: TypeName<'_>,
    walk: &mut CorlibWalk,
    wanted: &BTreeSet<String>,
) -> BTreeMap<String, MethodId> {
    const MAX_BASE_DEPTH: usize = 16;
    let mut sig: BTreeMap<String, MethodId> = BTreeMap::new();
    if wanted.is_empty() {
        return sig;
    }
    let mut current: Option<(String, String)> =
        Some((name.namespace.into(), name.name.into()));
    for _ in 0..MAX_BASE_DEPTH {
        let Some((namespace, type_name)) = current.take() else {
            break;
        };
        let mut method_row: u32 = 0;
        let mut own: Vec<(u32, String, Vec<SigType>, u32)> = Vec::new();
        let mut extends: Option<Token> = None;
        for type_def in corlib.type_defs() {
            let is_target = type_def
                .name()
                .is_some_and(|n| n.namespace == namespace && n.name == type_name);
            for method in type_def.methods() {
                method_row += 1;
                if !is_target || method.flags() & METHOD_VIRTUAL == 0 {
                    continue;
                }
                let method_name: String = method.name().unwrap_or("").into();
                let signature = method.signature();
                let params: Vec<SigType> = signature
                    .as_ref()
                    .map(|signature| signature.parameters.clone())
                    .unwrap_or_default();
                let arity = signature.as_ref().map_or(0, |sig| sig.generic_param_count);
                own.push((method_row, method_name, params, arity));
            }
            if is_target {
                extends = Some(type_def.extends());
                break;
            }
        }
        if extends.is_none() {
            break;
        }
        for (row, method_name, params, arity) in own {
            let key = sig_encode(corlib, &method_name, &params, arity, &[]);
            if sig.contains_key(&key) {
                continue;
            }
            if !wanted.contains(&key) {
                continue;
            }
            materialize_corlib_method_row(
                module,
                resolution,
                corlib,
                row,
                walk,
            );
            if let Some(id) = module.resolve(LAZY_CORLIB_ASM, Token::new(METHOD_DEF, row)) {
                sig.insert(key, id);
            }
        }
        current = extends
            .filter(|token| token.row() != 0)
            .and_then(|token| corlib.type_token_name(token))
            .map(|base| (base.namespace.into(), base.name.into()));
    }
    sig
}

/// Loads a managed corlib (assembly 0) and a program (assembly 1) into one [`Module`],
/// resolving the program's cross-assembly calls to the corlib's methods by name.
///
/// The corlib loads first into assembly slot 0 -- its types take the low [`crate::TypeId`]
/// range and its methods are recorded in a [`NameIndex`]; its own entry-point token (if any)
/// is ignored, since a corlib is a library. The program then loads into slot 1 at a type
/// offset past the corlib's types, and each cross-assembly `MemberRef` it makes is resolved
/// against the index (falling back to a Rust intrinsic only when the index has no match).
///
/// # Errors
/// [`LoadError::NoEntryPoint`] if the program names no entry point, or
/// [`LoadError::EntryHasNoBody`] if the program's entry-point token has no loadable body.
pub fn load_with_corlib<'c, 'p>(
    corlib: &SourceAssembly<'c>,
    program: &SourceAssembly<'p>,
) -> Result<Program, LoadError> {
    load_with_corlib_and_libraries(corlib, &[], program)
}

/// [`load_with_corlib_and_libraries`] for exactly one library (e.g. `System.Device.Gpio`):
/// corlib -> asm 0, library -> asm 1, program -> asm 2.
///
/// # Errors
/// As [`load_with_corlib_and_libraries`].
pub fn load_with_corlib_and_library<'c, 'l, 'p>(
    corlib: &SourceAssembly<'c>,
    library: &SourceAssembly<'l>,
    program: &SourceAssembly<'p>,
) -> Result<Program, LoadError> {
    load_with_corlib_and_libraries(corlib, core::slice::from_ref(library), program)
}

/// Like [`load_with_corlib`] but loads any number of LIBRARY assemblies (e.g.
/// `System.Device.Gpio`, `Lamella.Net.Time`, `System.Net.NetworkInformation`) between corlib
/// and the program: corlib -> asm 0, the libraries -> asm 1..=N in the given order, program ->
/// asm N+1. Every cross-assembly reference -- a program `newobj` of a library type, a virtual
/// call into a library base, a static call, a library's own call into corlib or a sibling
/// library -- resolves by name through the shared indices, exactly as a two-assembly load
/// resolves a program's references to corlib. This is the deploy shape for a driver or protocol
/// stack: the corlib, the device/net API assemblies, the app.
///
/// **The library ORDER you pass does not change what binds** -- only which assembly id each image
/// gets. That holds because this function SORTS them ([`library_load_order`]), so each library
/// loads after the ones it references; it does not hold of the underlying single pass, which binds
/// each assembly's references against the names loaded so far.
///
///
/// # Errors
/// [`LoadError::NoEntryPoint`] if the program names no entry point;
/// [`LoadError::EntryHasNoBody`] if the entry-point token has no loadable body.
///
/// # Panics
/// If given more than 253 libraries -- assembly ids are 8-bit (corlib 0, libraries 1..=N,
/// program N+1), and no deploy tier approaches that.
pub fn load_with_corlib_and_libraries<'c, 'l, 'p>(
    corlib: &SourceAssembly<'c>,
    libraries: &[SourceAssembly<'l>],
    program: &SourceAssembly<'p>,
) -> Result<Program, LoadError> {
    let mut loaded = load_with_corlib_and_libraries_unfrozen(corlib, libraries, program)?;
    loaded.module.freeze();
    Ok(loaded)
}

/// [`load_with_corlib_and_libraries`] for an assembly whose methods a host calls by name: `library`
/// need not name an entry point, and the module is returned without one.
///
/// `library` is loaded last and takes the last assembly id, as a program does, and every assembly's
/// types and methods bind as they do there. ([`load_library`] loads a library with nothing beside it.)
///
/// # Errors
/// As [`load_with_corlib_and_libraries`], except that a missing entry point is not an error.
///
/// # Panics
/// As [`load_with_corlib_and_libraries`].
pub fn load_library_with_corlib_and_libraries<'c, 'l, 'p>(
    corlib: &SourceAssembly<'c>,
    libraries: &[SourceAssembly<'l>],
    library: &SourceAssembly<'p>,
) -> Result<Module, LoadError> {
    refuse_together(corlib, libraries, library)?;
    let (mut module, _, _) = load_assemblies_lowered(corlib, libraries, library, None)?;
    module.freeze();
    Ok(module)
}

/// [`load_with_corlib_and_library`] WITHOUT the final freeze -- for baking (`write_baked`), which
/// needs the unfrozen module. See [`load_unfrozen`].
///
/// # Errors
/// As [`load_with_corlib_and_library`].
pub fn load_with_corlib_and_library_unfrozen<'c, 'l, 'p>(
    corlib: &SourceAssembly<'c>,
    library: &SourceAssembly<'l>,
    program: &SourceAssembly<'p>,
) -> Result<Program, LoadError> {
    load_with_corlib_and_libraries_unfrozen(corlib, core::slice::from_ref(library), program)
}

/// [`load_with_corlib_and_libraries`] WITHOUT the final freeze -- for baking (`write_baked`),
/// which needs the unfrozen module. See [`load_unfrozen`]. This is the one loading core every
/// `load_with_corlib*` variant delegates to.
///
/// # Errors
/// As [`load_with_corlib_and_libraries`].
///
/// # Panics
/// As [`load_with_corlib_and_libraries`].
pub fn load_with_corlib_and_libraries_unfrozen<'c, 'l, 'p>(
    corlib: &SourceAssembly<'c>,
    libraries: &[SourceAssembly<'l>],
    program: &SourceAssembly<'p>,
) -> Result<Program, LoadError> {
    refuse_together(corlib, libraries, program)?;
    load_with_corlib_and_libraries_lowered(corlib, libraries, program, None)
        .map(|(program, _)| program)
}

/// Refuses a set of assemblies this runtime cannot run together: one demands a feature it does not
/// implement ([`refuse_unmet_demands`]), or a type cannot be told from another of its name
/// ([`refuse_same_named_types`]).
fn refuse_together(
    corlib: &Assembly<'_>,
    libraries: &[SourceAssembly<'_>],
    last: &Assembly<'_>,
) -> Result<(), LoadError> {
    let mut all: alloc::vec::Vec<&Assembly<'_>> = alloc::vec::Vec::with_capacity(libraries.len() + 2);
    all.push(corlib);
    all.extend(libraries.iter());
    all.push(last);
    runtime_async::check_all(Some(corlib), &all)?;
    refuse_unmet_demands(&all)?;
    refuse_same_named_types(&all)
}

/// [`load_with_corlib_unfrozen`] with a GIVEN set of the program's closed generic instantiations
/// MONOMORPHIZED: each one becomes its own type identity, and the call sites that reach it bind to
/// members of that identity instead of leaving the `UnloweredGeneric` mark the bake refuses on.
///
/// **THE SET IS A PARAMETER, AND SO IS EACH INSTANTIATION'S CANONICAL NAME.** This crate
/// collects nothing and spells nothing: both already exist in the AOT tier, and a second collector
/// or a second spelling would be a source of drift rather than a second opinion. See
/// [`monomorphize`] for the whole argument. The other `load_with_corlib*` entry points pass the set
/// [`monomorphize::collect_instantiations`] answers; an EMPTY set here leaves every call site that
/// reaches one of the program's instantiations marked, which is the state the bake refuses by name.
///
/// The corlib's own PLAN -- what its code names for itself, [`monomorphize::collect_reference_plans`]
/// -- is lowered beside the set whatever the set is, because the module holds that code.
/// [`monomorphize::Lowering::types`] answers for the given set alone and
/// [`monomorphize::Lowering::reference_types`] for the plan.
///
/// Returns the loaded program together with what the pass lowered and REFUSED. A refusal leaves its
/// call sites marked, so `Module::validate_profile` still reports them and the bake still stops.
///
/// # Errors
/// As [`load_with_corlib_and_libraries`].
///
/// # Panics
/// As [`load_with_corlib_and_libraries`].
pub fn load_with_corlib_monomorphized<'c, 'p>(
    corlib: &SourceAssembly<'c>,
    program: &SourceAssembly<'p>,
    instantiations: &[monomorphize::Instantiation],
) -> Result<(Program, monomorphize::Lowering), LoadError> {
    runtime_async::check_all(Some(corlib), &[corlib, program])?;
    load_with_corlib_and_libraries_lowered(corlib, &[], program, Some(instantiations))
}

/// The libraries among `available` that `program` references, directly or through another of them,
/// as positions in `available`, in the order the loaders give them assembly ids: each one after
/// every library it references, ties kept in `available`'s order.
///
/// **A REFERENCE IS MATCHED BY NAME, AS [`library_load_order`] MATCHES ONE**: a name is the one
/// identity an `AssemblyRef` and the image it names both carry. Where two of `available` share a
/// name the first is taken, because a compiler's reference set is first-declarer-wins, so the first
/// is the one the program was compiled against.
///
/// **A NAME NOTHING ANSWERS ADDS NOTHING, AND IS NOT REFUSED HERE.** The corlib takes its own slot
/// and is not among `available`. A library built by .NET's compiler names `System.Runtime` or
/// `netstandard`, whose types the loaders resolve into the corlib by name, so a missing ASSEMBLY is
/// not yet a missing MEMBER. Whether a member resolves is the load's question, and the load names
/// the member it could not.
///
/// # Errors
/// [`LoadError::CircularLibraryReferences`] if the referenced libraries reference each other in a
/// cycle.
pub fn referenced_libraries(
    program: &Assembly<'_>,
    available: &[SourceAssembly<'_>],
) -> Result<Vec<usize>, LoadError> {
    let taken = Assembly::referenced_assemblies(program, available);
    let chosen: Vec<SourceAssembly<'_>> =
        taken.iter().map(|&position| available[position].clone()).collect();
    let order = library_load_order(&chosen)?;
    Ok(order.into_iter().map(|index| taken[index]).collect())
}

/// The order to LOAD `libraries` in, so each one loads after every library it references.
///
/// # Why the loader sorts instead of trusting the caller
///
/// `load_assembly` does two things in one pass over an assembly: it DECLARES that assembly's names
/// into the shared indices, and it BINDS that assembly's own references against the indices as they
/// stand at that moment. So a library loaded before one it references cannot bind to it -- the
/// names are not there yet -- and the calls are left resolving to nothing.
///
/// **That is silent.** The image loads, the program runs if it never reaches those calls, and only
/// `Module::validate_profile` reports them. Measured on this tree's own fixtures: `Lamella.Net.Time`
/// then `Lamella.Net.Time.Nts` gives ZERO violations, and the same two swapped gives THREE, in
/// `NtsClient.ProtectedSync` and `NtsClient.Fail`. In one measured case, a board support assembly
/// loaded before its dependencies gives 18, among them the calls its GPIO constructor makes.
///
/// Sorting here rather than asking callers to topologically sort is what makes
/// [`load_with_corlib_and_libraries`]'s documented contract -- that order never changes what binds
/// -- TRUE.
///
/// # What it does not attempt
///
/// A reference to a name that is not among `libraries` (corlib, or an assembly the caller did not
/// pass) is ignored: corlib always loads first, and a genuinely missing assembly is a binding
/// failure that `validate_profile` already names better than an ordering error could.
fn library_load_order(libraries: &[SourceAssembly<'_>]) -> Result<Vec<usize>, LoadError> {
    let names: Vec<Option<&str>> = libraries.iter().map(|lib| lib.assembly_name()).collect();
    let mut needs: Vec<Vec<usize>> = alloc::vec![Vec::new(); libraries.len()];
    for (position, library) in libraries.iter().enumerate() {
        for reference in library.assembly_refs() {
            let Some(wanted) = reference.name() else {
                continue;
            };
            for (other, name) in names.iter().enumerate() {
                if other != position && *name == Some(wanted) {
                    needs[position].push(other);
                }
            }
        }
    }
    let mut placed = alloc::vec![false; libraries.len()];
    let mut order = Vec::with_capacity(libraries.len());
    while order.len() < libraries.len() {
        let next = (0..libraries.len())
            .find(|&i| !placed[i] && needs[i].iter().all(|&dep| placed[dep]));
        let Some(next) = next else {
            return Err(LoadError::CircularLibraryReferences);
        };
        placed[next] = true;
        order.push(next);
    }
    Ok(order)
}

/// [`load_assemblies_lowered`] for a program, which must name an entry point with a body to run.
///
/// # Errors
/// As [`load_with_corlib_and_libraries`].
///
/// # Panics
/// As [`load_with_corlib_and_libraries`].
fn load_with_corlib_and_libraries_lowered<'c, 'l, 'p>(
    corlib: &SourceAssembly<'c>,
    libraries: &[SourceAssembly<'l>],
    program: &SourceAssembly<'p>,
    requested: Option<&[monomorphize::Instantiation]>,
) -> Result<(Program, monomorphize::Lowering), LoadError> {
    if program.image().entry_point_token() == 0 {
        return Err(LoadError::NoEntryPoint);
    }
    let (module, entry, lowering) = load_assemblies_lowered(corlib, libraries, program, requested)?;
    let entry = entry.ok_or(LoadError::EntryHasNoBody)?;
    Ok((Program { module, entry }, lowering))
}

/// The one loading core. `requested` is the PROGRAM's closed generic instantiations, or `None` for
/// the set [`monomorphize::collect_instantiations`] answers; the references' own plans are collected
/// and lowered beside them here, so an empty slice still lowers what the corlib and the libraries
/// name for themselves.
///
/// `program` may be a library: the entry point comes back as `None` when it names none, or one with
/// no body.
///
/// # Errors
/// As [`load_with_corlib_and_libraries`], the entry point's two aside.
///
/// # Panics
/// As [`load_with_corlib_and_libraries`].
fn load_assemblies_lowered<'c, 'l, 'p>(
    corlib: &SourceAssembly<'c>,
    libraries: &[SourceAssembly<'l>],
    program: &SourceAssembly<'p>,
    requested: Option<&[monomorphize::Instantiation]>,
) -> Result<(Module, Option<MethodId>, monomorphize::Lowering), LoadError> {
    assert!(
        libraries.len() <= usize::from(u8::MAX) - 2,
        "assembly ids are 8-bit: corlib + at most {} libraries + the program",
        usize::from(u8::MAX) - 2
    );
    let ordered: alloc::vec::Vec<SourceAssembly<'l>> = {
        let order = library_load_order(libraries)?;
        order.into_iter().map(|position| libraries[position].clone()).collect()
    };
    let libraries: &[SourceAssembly<'l>] = &ordered;
    #[cfg(feature = "generics")]
    let mut names = monomorphize::names::Names::default();
    #[cfg(feature = "generics")]
    let collected: Vec<monomorphize::Instantiation> = match requested {
        Some(_) => Vec::new(),
        None => {
            let mut references: Vec<Assembly<'_>> = Vec::with_capacity(1 + libraries.len());
            references.push(corlib.clone());
            references.extend(libraries.iter().cloned());
            monomorphize::reached_by_program(program, &references, &mut names).types
        }
    };
    #[cfg(not(feature = "generics"))]
    let collected: Vec<monomorphize::Instantiation> = Vec::new();
    let instantiations: &[monomorphize::Instantiation] = requested.unwrap_or(&collected);
    let mut module = Module::new();
    let mut index = NameIndex::new();
    let mut type_index = TypeNameIndex::new();
    let mut field_index = FieldNameIndex::new();
    let corlib_type_offset = module.type_count();
    let mut heirs: Vec<GenericBaseHeir<'_>> = Vec::new();
    load_assembly_collecting(
        &mut module,
        corlib,
        flash_cil,
        0,
        &mut index,
        &mut type_index,
        &mut field_index,
        true,
        &mut heirs,
        &[],
    );
    let mut library_type_offsets: Vec<usize> = Vec::with_capacity(libraries.len());
    for (position, library) in libraries.iter().enumerate() {
        library_type_offsets.push(module.type_count());
        load_assembly_collecting(
            &mut module,
            library,
            flash_cil,
            1 + position as u8,
            &mut index,
            &mut type_index,
            &mut field_index,
            true,
            &mut heirs,
            &[],
        );
    }
    let program_asm = 1 + libraries.len() as u8;
    let program_type_offset = module.type_count();
    let entry = load_assembly_collecting(
        &mut module,
        program,
        flash_cil,
        program_asm,
        &mut index,
        &mut type_index,
        &mut field_index,
        true,
        &mut heirs,
        &[],
    );
    #[cfg_attr(not(feature = "generics"), allow(unused_mut))]
    let mut every_source: Vec<monomorphize::DefinitionSource<'_>> = {
        let mut sources = Vec::with_capacity(3 + libraries.len());
        sources.push(monomorphize::DefinitionSource {
            assembly: program.clone(),
            asm: program_asm,
            type_offset: Some(program_type_offset),
        });
        sources.push(monomorphize::DefinitionSource {
            assembly: corlib.clone(),
            asm: 0,
            type_offset: Some(corlib_type_offset),
        });
        for (position, library) in libraries.iter().enumerate() {
            sources.push(monomorphize::DefinitionSource {
                assembly: library.clone(),
                asm: 1 + position as u8,
                type_offset: Some(library_type_offsets[position]),
            });
        }
        sources
    };
    #[cfg(feature = "generics")]
    let plans = {
        let mut references: Vec<Assembly<'_>> = Vec::with_capacity(1 + libraries.len());
        references.push(corlib.clone());
        references.extend(libraries.iter().cloned());
        monomorphize::reached_by_references(program, &references, &mut names).types
    };
    #[cfg(not(feature = "generics"))]
    let plans: Vec<monomorphize::Instantiation> = Vec::new();
    #[cfg(feature = "generics")]
    let metadata = names.metadata();
    #[cfg(feature = "generics")]
    let metadata = metadata.as_deref().map(resident_bytes);
    #[cfg(feature = "generics")]
    every_source.extend(metadata.and_then(monomorphize::names::read).map(|assembly| named_together(assembly, program_asm + 1)));
    let sources = if cfg!(feature = "generics") { &every_source[..] } else { &every_source[..1] };
    let lowering = monomorphize::monomorphize_with_reference_plans(
        &mut module,
        sources,
        &type_index,
        &field_index,
        flash_cil,
        instantiations,
        plans,
        &heirs,
        None,
    );
    if let Some(message) = &lowering.exception_of_two_meanings {
        return Err(LoadError::SameNamedTypes(message.clone()));
    }
    relink_generic_base_heirs(&mut module, &heirs, &lowering);
    rebind_relinked_field_refs(&mut module, &heirs, sources, &mut field_index);
    monomorphize::name_unlowered_sites(&mut module, sources, &lowering);
    #[cfg(feature = "runtime-async")]
    runtime_async::install(&mut module, sources, &lowering)?;
    let _ = settle::settle(&mut module, &every_source, &lowering.constructed, &lowering.member_sites, None, None);
    #[cfg(feature = "generics")]
    zeros::fill(&mut module, &every_source, &lowering.constructed);
    #[cfg(feature = "csharp-1-and-2-rules")]
    if let Some(entry) = entry {
        bind_csharp_rules(&mut module, corlib, entry);
    }
    Ok((module, entry, lowering))
}

/// Read the core library itself. A program or a referenced assembly can declare
/// the same names, and a lazy load need never materialize the marker type.
#[cfg(feature = "csharp-1-and-2-rules")]
fn bind_csharp_rules(module: &mut Module, corlib: &Assembly<'_>, entry: MethodId) {
    for definition in corlib.type_defs() {
        let Some(name) = definition.name() else { continue };
        if name.namespace == "Lamella.Runtime" {
            let first = match name.name {
                "CSharp1Rules" => true,
                "CSharp2Rules" => false,
                _ => continue,
            };
            module.set_csharp_1_and_2_rules(entry, first);
            return;
        }
    }
}

/// The assembly of names ([`monomorphize::names`]) as a source of a load, loaded as `asm`. It declares no type, so it needs no place among
/// the module's types.
#[cfg(feature = "generics")]
fn named_together(assembly: Assembly<'_>, asm: u8) -> monomorphize::DefinitionSource<'_> {
    monomorphize::DefinitionSource { assembly, asm, type_offset: Some(0) }
}

/// [`load_with_corlib`] WITHOUT the final freeze -- see [`load_unfrozen`].
///
/// # Errors
/// As [`load_with_corlib`].
pub fn load_with_corlib_unfrozen<'c, 'p>(
    corlib: &SourceAssembly<'c>,
    program: &SourceAssembly<'p>,
) -> Result<Program, LoadError> {
    load_with_corlib_and_libraries_unfrozen(corlib, &[], program)
}

/// Loads one assembly into `module` under assembly id `asm`, returning the entry-point
/// [`MethodId`] if the assembly's CLI header names one (a corlib library has none, which is
/// not an error here -- the caller decides whether a missing entry point matters).
///
/// `type_offset` is `module.type_count()` captured before this assembly loads: an
/// assembly-local type index `i` becomes the global [`crate::TypeId`] `type_offset + i`. The
/// per-type recursion (field layout / vtable / signature maps) stays on local indices into
/// the collected `extends`/`virtuals`/fields vectors; only the calls that bind into the
/// shared `module` use the global id and the real `asm`. When `resolve_external`, a
/// `MemberRef` is first looked up in `index` (so a call to a corlib-defined method binds to
/// the corlib's [`MethodId`]); only an unindexed member falls through to a Rust intrinsic.
/// Every method this assembly defines (managed-body or `runtime`) is inserted into `index`.
///
/// `materialize` decides where each method's CIL lives ([`CilMaterializer`]). Taking a plain
/// [`Assembly`] rather than a [`SourceAssembly`] is what lets a caller load a PE that does NOT
/// outlive the module -- it must then pass [`ram_cil`], since [`flash_cil`] will not type-check
/// against a non-`'static` `'pe`.
fn load_assembly<'pe>(
    module: &mut Module,
    assembly: &Assembly<'pe>,
    materialize: CilMaterializer<'pe>,
    asm: u8,
    index: &mut NameIndex,
    type_index: &mut TypeNameIndex,
    field_index: &mut FieldNameIndex,
    resolve_external: bool,
) -> Option<MethodId> {
    load_assembly_collecting(
        module,
        assembly,
        materialize,
        asm,
        index,
        type_index,
        field_index,
        resolve_external,
        &mut Vec::new(),
        &[],
    )
}

/// A type whose `extends` is a `TypeSpec` -- it derives from a CONSTRUCTED GENERIC base
/// (`class Derived : Base<int>`), whose identity does not exist while this walk is running.
///
/// **THE ORDINARY WALK CANNOT FINISH SUCH A TYPE AND MUST NOT PRETEND TO.** `Base<int>` is a type
/// the MONOMORPHIZER makes, and it makes it after every assembly has loaded -- so at this point
/// there is no field layout to inherit, no vtable to extend and no id to record as the base. Every
/// one of the four resolutions this walk performs ([`base_type_id`], [`resolve_base_fields`],
/// [`resolve_base_vtable`], [`compute_sig_methods`]) answers for a `TypeDef` or a `TypeRef` and
/// has nothing to say about a `TypeSpec`, so each one silently produced a type with NO BASE AT
/// ALL: an inherited field read trapped, `isinst` answered false, and an override reached through
/// a base-typed reference ran the BASE body.
///
/// So the type is recorded here with the raw material a second pass needs, and
/// [`relink_generic_base_heirs`] finishes it once the base instantiation exists.
///
///
struct GenericBaseHeir<'pe> {
    /// The assembly the type was declared in -- its own tokens' space, and what its virtual
    /// methods' signature keys have to be encoded against.
    assembly: Assembly<'pe>,
    /// Its assembly id, for rebinding its field tokens.
    asm: u8,
    /// Its module type id.
    type_id: u32,
    /// How its base is reached.
    base: HeirBase,
    /// Its OWN instance fields, in declaration order -- the token to rebind and the zero value.
    own_fields: Vec<(Token, Value, Option<Token>)>,
    /// The qualified name each of [`own_fields`](Self::own_fields) is published under, for another
    /// assembly's `MemberRef` to find: see [`rebind_relinked_field_refs`].
    own_field_keys: Vec<Option<String>>,
    /// Its OWN virtual methods, in declaration order.
    virtuals: Vec<VirtualMethod>,
    /// Its OWN non-virtual instance methods, in declaration order.
    nonvirtuals: Vec<VirtualMethod>,
    /// The signature keys the interfaces THIS TYPE ITSELF lists declare -- ECMA-334 20.4.2's
    /// re-listing set, carried here because this pass rebuilds the dispatch map `build_sig_methods`
    /// wrote and would otherwise apply the rule with an empty set, which reads as "nothing re-lists".
    relisted: BTreeSet<String>,
}

/// How a [`GenericBaseHeir`] reaches its base: directly, as the constructed generic it names, or
/// through an ancestor that is itself a heir and so is not finished until this pass finishes it.
enum HeirBase {
    /// The `TypeSpec` naming the constructed generic base, resolved once the monomorphizer has
    /// emitted the instantiation.
    Constructed(Token),
    /// An ordinary base that is ITSELF in this set -- so the layout and vtable to inherit are the
    /// ones this pass is about to write, not the ones the ordinary walk left.
    Relinked(TypeId),
}

/// Records `type_id` as the runtime type of an [`IntrinsicType`], when this type is one of the
/// types whose instances the runtime represents STRUCTURALLY and which therefore cannot name
/// themselves.
///
fn record_intrinsic_type(module: &mut Module, namespace: &str, name: &str, type_id: u32) {
    let Some(which) = IntrinsicType::from_qualified_name(namespace, name) else {
        return;
    };
    if module.intrinsic_type_id(which).is_none() {
        module.set_intrinsic_type_id(which, type_id);
    }
}

/// [`load_assembly`], additionally collecting every type whose base is a constructed generic
/// (see [`GenericBaseHeir`]) into `heirs` for the monomorphizer's second pass.
#[allow(clippy::too_many_arguments)]
fn load_assembly_collecting<'pe>(
    module: &mut Module,
    assembly: &Assembly<'pe>,
    materialize: CilMaterializer<'pe>,
    asm: u8,
    index: &mut NameIndex,
    type_index: &mut TypeNameIndex,
    field_index: &mut FieldNameIndex,
    resolve_external: bool,
    heirs: &mut Vec<GenericBaseHeir<'pe>>,
    references: &[&Assembly<'_>],
) -> Option<MethodId> {
    let type_offset = module.type_count();
    let entry_token = assembly.image().entry_point_token();

    let mut entry = None;
    let mut string_tokens = BTreeSet::new();
    let mut bcl_call_tokens = BTreeSet::new();
    let mut newarr_tokens = BTreeSet::new();
    let mut callvirt_tokens = BTreeSet::new();
    let mut newobj_tokens = BTreeSet::new();
    let mut ldtoken_field_tokens = BTreeSet::new();
    let mut static_field_ref_tokens = BTreeSet::new();
    let mut instance_field_ref_tokens = BTreeSet::new();
    let mut ldtoken_type_tokens = BTreeSet::new();
    let mut type_test_tokens = BTreeSet::new();
    let mut box_tokens = BTreeSet::new();
    let mut generic_call_tokens = BTreeSet::new();
    let mut value_type_method_rows: BTreeSet<u32> = BTreeSet::new();
    let mut list_ctor_rows: BTreeMap<u32, u16> = BTreeMap::new();
    let mut sizeof_tokens: BTreeSet<Token> = BTreeSet::new();
    let mut value_type_tokens: Vec<Token> = Vec::new();
    let mut methoddef_sigs: BTreeMap<u32, (String, Vec<SigType>, u32)> = BTreeMap::new();
    #[cfg(feature = "reflection")]
    let mut virtual_methods: BTreeSet<Token> = BTreeSet::new();
    let mut type_extends: Vec<Token> = Vec::new();
    let mut type_interfaces: Vec<Vec<Token>> = Vec::new();
    let mut type_virtuals: Vec<Vec<VirtualMethod>> = Vec::new();
    let mut type_nonvirtuals: Vec<Vec<VirtualMethod>> = Vec::new();
    let mut type_is_value_type: Vec<bool> = Vec::new();
    let mut own_fields: Vec<Vec<(Token, Value, Option<Token>)>> = Vec::new();
    let mut pending_static_structs: Vec<(usize, Token)> = Vec::new();
    let mut instance_field_keys: BTreeMap<u32, String> = BTreeMap::new();
    let mut method_row: u32 = 0;
    let mut field_row: u32 = 0;
    let mut type_row: u32 = 0;
    index_enum_zeros(assembly, &mut field_index.enum_zeros);
    let generic_definitions = generic_definition_rows(assembly);
    for type_def in assembly.type_defs() {
        type_row += 1;
        let is_generic_definition = generic_definitions.contains(&type_row);
        let is_enum = is_enum_type(assembly, type_def.extends());
        if is_enum && has_flags_attribute(assembly, Token::new(TYPE_DEF, type_row)) {
            module.set_enum_flags(asm, Token::new(TYPE_DEF, type_row).0);
        }
        let mut own = Vec::new();
        let statics_start = module.static_field_count();
        for field in type_def.fields() {
            field_row += 1;
            let token = Token::new(FIELD, field_row);
            if field.is_static() {
                if !field.is_literal() {
                    let default =
                        default_field_value_of(assembly, field.signature(), &field_index.enum_zeros);
                    let pending = pending_struct_field_type(&default, field.signature());
                    module.bind_static_field(asm, token, default);
                    if let (Some(value_type), Some(slot)) =
                        (pending, module.static_field_slot(asm, token))
                    {
                        pending_static_structs.push((slot, value_type));
                    }
                    let types = TypeSource { assembly, asm, type_offset: Some(type_offset), type_index: Some(&*type_index), references };
                    let storage = field.signature().and_then(|sig| field_storage(&sig, &|token| struct_type_id(module, asm, token, Some(types))));
                    if let (Some(storage), Some(slot)) = (storage, module.static_field_slot(asm, token)) {
                        module.set_static_storage(slot, storage);
                    }
                    if let (Some(field_name), Some(slot)) =
                        (field.name(), module.static_field_slot(asm, token))
                    {
                        if let Some((ns, tn)) = key_type_name(assembly, &type_def) {
                            field_index.statics.insert(field_key(&ns, &tn, field_name), slot);
                        }
                    }
                } else if is_enum {
                    if let (Some(name), Some(constant)) = (field.name(), field.constant()) {
                        let type_token = Token::new(TYPE_DEF, type_row).0;
                        if matches!(constant, ConstantValue::I8(_) | ConstantValue::U8(_)) {
                            module.set_enum_wide(asm, type_token);
                        }
                        if enum_constant_is_unsigned(&constant) {
                            module.set_enum_unsigned(asm, type_token);
                        }
                        module.set_enum_width(asm, type_token, enum_constant_width(&constant));
                        if let Some(value) = constant_as_i64(constant) {
                            module.set_enum_constant(asm, type_token, value, name.into());
                        }
                    }
                }
                continue;
            }
            if is_enum && field.name() == Some("value__") {
                record_enum_underlying(module, asm, Token::new(TYPE_DEF, type_row).0, field.signature());
            }
            if let (Some((ns, tn)), Some(field_name)) = (key_type_name(assembly, &type_def), field.name()) {
                instance_field_keys.insert(token.0, field_key(&ns, &tn, field_name));
            }
            let default =
                default_field_value_of(assembly, field.signature(), &field_index.enum_zeros);
            let pending = pending_struct_field_type(&default, field.signature());
            own.push((token, default, pending));
        }
        let type_id = module.add_type(Vec::new());
        // Reflected arrays need defining-token primitive/enum zeroes and special shapes.
        // An ordinary named element already has a type identity, so needs no extra cast record.
        let own_token = Token::new(TYPE_DEF, type_row);
        newarr_tokens.insert(own_token);
        if type_def.name().is_some_and(|name| {
            !matches!(
                cast_elem_of_name(asm, name.namespace, name.name, own_token),
                CastElem::Named(_)
            ) || is_array_base_name(name.namespace, name.name)
        }) {
            // Array-base records retain their marks when the image is reopened without reflection.
            type_test_tokens.insert(own_token);
        }
        module.bind_static_slot_range(
            statics_start as u32,
            module.static_field_count() as u32,
            type_id,
        );
        if let Some(name) = type_def.name() {
            record_intrinsic_type(module, name.namespace, name.name, type_id);
            if let Some((ns, tn)) = key_type_name(assembly, &type_def) {
                type_index.insert(type_key(&ns, &tn), type_id);
            }
            module.bind_type_name(asm, Token::new(TYPE_DEF, type_row), name.name.into());
            if let Some(full_name) = assembly.type_full_name(own_token) {
                module.bind_type_full_name(type_id, full_name);
            }
            if module.assembly_name(asm).is_none() {
                module.bind_assembly_name(asm, assembly_display_name(assembly));
            }
            #[cfg(feature = "NETMFv4_4")]
            {
                if name.name != "<Module>" {
                    module.add_assembly_type(asm, asm_key(asm, Token::new(TYPE_DEF, type_row).0));
                }
            }
            if let Some(kind) = primitive_value_kind(name.namespace, name.name) {
                module.set_primitive_type_token(asm, Token::new(TYPE_DEF, type_row), &kind);
            }
        }
        for (token, _, _) in &own {
            module.bind_field_type(asm, *token, type_id);
        }
        if let [(_, first, None)] = own.as_slice() {
            let first = first.clone();
            let rest = type_def.repeated_field_count().saturating_sub(1) as usize;
            own.extend(core::iter::repeat_n((NO_FIELD, first, None), rest));
        }
        own_fields.push(own);
        type_extends.push(type_def.extends());
        type_interfaces.push(type_def.interfaces().collect());

        let mut virtuals = Vec::new();
        let mut nonvirtuals = Vec::new();
        let type_name = type_def.name();
        let is_delegate = is_delegate_type(assembly, type_def.extends());
        let is_value_type = type_def.is_value_type() && !is_special_reference_base(type_def.name());
        type_is_value_type.push(is_value_type);
        if is_value_type {
            value_type_tokens.push(Token::new(TYPE_DEF, type_row));
        }
        for method in type_def.methods() {
            method_row += 1;
            if is_value_type {
                value_type_method_rows.insert(method_row);
            }
            let token = Token::new(METHOD_DEF, method_row);
            let name: String = method.name().unwrap_or("").into();
            let method_sig = method.signature();
            let params: Vec<SigType> = method_sig
                .as_ref()
                .map(|sig| sig.parameters.clone())
                .unwrap_or_default();
            let return_type: Option<SigType> = method_sig.as_ref().map(|sig| sig.return_type.clone());
            let generic_arity = method_sig.as_ref().map_or(0, |sig| sig.generic_param_count);
            methoddef_sigs.insert(method_row, (name.clone(), params.clone(), generic_arity));
            #[cfg(feature = "reflection")]
            if method.flags() & METHOD_VIRTUAL != 0 {
                virtual_methods.insert(token);
            }
            if is_delegate {
                if name == ".ctor" {
                    module.mark_delegate_ctor(asm, token, Some(type_id));
                } else if name == "Invoke" {
                    let count = u16::try_from(params.len()).unwrap_or(u16::MAX);
                    module.mark_delegate_invoke(asm, token, count);
                }
            }
            if name == ".ctor" {
                if let Some(name_parts) = type_name {
                    let count = u16::try_from(params.len()).unwrap_or(0);
                    if same_assembly_list_ctor(name_parts.namespace, name_parts.name) {
                        list_ctor_rows.insert(method_row, count);
                    }
                }
            }
            let runtime_supplied = method.is_runtime_impl()
                || has_runtime_provided_attribute(assembly, token)
                || type_name.is_some_and(|declaring| intrinsic_by_name(declaring, &name));
            let intrinsic = if assembly.is_delegate_copy(type_name, &method, method_sig.as_ref()) {
                Some(intrinsic!(delegate_copy_entries))
            } else if runtime_supplied {
                type_name.and_then(|declaring| {
                    bcl_intrinsic(declaring.namespace, declaring.name, &name, method_sig.as_ref())
                })
            } else {
                None
            };
            if let Some((func, intr_id)) = intrinsic {
                let id = module.add_intrinsic(asm, func, intr_id, arg_count(&method));
                if !method.is_static() {
                    module.mark_takes_this(id);
                }
                module.bind_token(asm, token, id);
                module.set_method_type(id, type_id);
                if let Some((ns, tn)) = key_type_name(assembly, &type_def) {
                    index.insert(
                        name_key(assembly, &ns, &tn, &name, generic_arity, &params, return_type.as_ref()),
                        id,
                    );
                }
                if method.flags() & METHOD_VIRTUAL != 0 {
                    virtuals.push(VirtualMethod {
                        id,
                        name: name.clone(),
                        params: params.clone(),
                        newslot: method.flags() & METHOD_NEWSLOT != 0,
                        generic_arity,
                    });
                }
                if token.0 == entry_token {
                    entry = Some(id);
                }
                continue;
            }
            let Some((body, raw_il)) = method.body_and_bytes() else {
                bind_pinvoke_target(assembly, module, asm, token, &method);
                if name == ".cctor" && !is_generic_definition {
                    register_external_static_ctor(module, asm, token, type_id);
                }
                continue;
            };
            #[cfg(all(feature = "reflection", feature = "code-in-place"))]
            for (position, instruction) in body.code.iter().enumerate() {
                if let (Opcode::Ldtoken, Operand::Token(named)) = (instruction.opcode, &instruction.operand) {
                    if matches!(named.table(), TYPE_DEF | TYPE_REF) {
                        module.note_typeof(asm, *named, typeof_can_ask(assembly, &body.code, position));
                    }
                }
            }
            for instruction in body.code.iter() {
                if let Operand::Token(operand) = &instruction.operand {
                    match instruction.opcode {
                        Opcode::Ldstr => {
                            string_tokens.insert(*operand);
                        }
                        Opcode::Callvirt | Opcode::Ldvirtftn => {
                            callvirt_tokens.insert(*operand);
                            if operand.table() == MEMBER_REF {
                                bcl_call_tokens.insert(*operand);
                            }
                            if operand.table() == METHOD_SPEC {
                                generic_call_tokens.insert(*operand);
                            }
                        }
                        Opcode::Call | Opcode::Ldftn if operand.table() == METHOD_SPEC => {
                            generic_call_tokens.insert(*operand);
                        }
                        Opcode::Call | Opcode::Ldftn if operand.table() == MEMBER_REF => {
                            bcl_call_tokens.insert(*operand);
                        }
                        Opcode::Newobj => {
                            if operand.table() == MEMBER_REF {
                                bcl_call_tokens.insert(*operand);
                            }
                            newobj_tokens.insert(*operand);
                        }
                        Opcode::Newarr => {
                            newarr_tokens.insert(*operand);
                            type_test_tokens.insert(*operand);
                        }
                        Opcode::Ldtoken if operand.table() == FIELD => {
                            ldtoken_field_tokens.insert(*operand);
                        }
                        Opcode::Ldfld | Opcode::Stfld | Opcode::Ldflda
                            if operand.table() == MEMBER_REF =>
                        {
                            instance_field_ref_tokens.insert(*operand);
                        }
                        Opcode::Ldsfld | Opcode::Stsfld | Opcode::Ldsflda
                            if operand.table() == MEMBER_REF =>
                        {
                            static_field_ref_tokens.insert(*operand);
                        }
                        Opcode::Ldtoken
                        | Opcode::Constrained
                        | Opcode::Box
                        | Opcode::Initobj
                        | Opcode::Mkrefany
                        | Opcode::Refanyval
                            if matches!(operand.table(), TYPE_DEF | TYPE_REF | TYPE_SPEC) =>
                        {
                            ldtoken_type_tokens.insert(*operand);
                            type_test_tokens.insert(*operand);
                            if matches!(instruction.opcode, Opcode::Box) {
                                box_tokens.insert(*operand);
                            }
                        }
                        Opcode::Castclass
                        | Opcode::Isinst
                        | Opcode::Box
                        | Opcode::Unbox
                        | Opcode::UnboxAny
                        | Opcode::Ldelema => {
                            type_test_tokens.insert(*operand);
                        }
                        Opcode::Sizeof => {
                            sizeof_tokens.insert(*operand);
                        }
                        _ => {}
                    }
                }
            }
            #[cfg(feature = "exceptions")]
            for clause in body.handlers.iter() {
                if let EhKind::Catch(catch_token) = clause.kind {
                    let tag = assembly.exception_tag(catch_token);
                    if tag != 0 {
                        module.bind_catch_type_tag(asm, catch_token, tag);
                    } else if let Some(signature @ lamella_metadata::SigType::GenericInst { .. }) =
                        assembly.type_spec_signature(catch_token)
                    {
                        // A constructed catch type takes its identity from its arguments
                        // (ECMA-335 II.9.4). Specialization binds the tag and clears the
                        // marker. A closed type can also occur only in the catch clause,
                        // so record its name here even if no copy will be emitted.
                        module.mark_unlowered_generic(asm, catch_token);
                        if let Some(spelled) = monomorphize::spell_site(assembly, &signature) {
                            module.bind_catch_type_tag(
                                asm,
                                catch_token,
                                lamella_cil_runtime::exception::exception_tag(&spelled),
                            );
                        }
                    }
                }
            }
            let cil = if method.is_static() && method.is_virtual() {
                let declaring = key_type_name(assembly, &type_def)
                    .map_or_else(String::new, |(ns, tn)| full_type_name(TypeName { namespace: &ns, name: &tn }));
                ram_cil(&monomorphize::static_virtual_body(module, asm, method.rid(), &declaring, &name))
            } else {
                materialize(raw_il)
            };
            let id = module.add_method(asm, cil, arg_count(&method));
            if !method.is_static() {
                module.mark_takes_this(id);
            }
            if is_interlocked_type(&type_def) {
                module.mark_uninterrupted(id);
            }
            if initializes_its_class(&type_def, &method) {
                module.mark_initializes_class(id);
            }
            let types = TypeSource { assembly, asm, type_offset: Some(type_offset), type_index: Some(&*type_index), references };
            record_slot_kinds(module, id, asm, &method, this_is_managed_pointer(&type_def), SlotGenerics::default(), Some(types));
            module.bind_token(asm, token, id);
            module.set_method_type(id, type_id);
            if asm == LAZY_CORLIB_ASM && is_finalizer_reset(&type_def, &method) {
                module.bind_finalizer_reset(id);
            }
            if asm == LAZY_CORLIB_ASM && is_task_dispatch(&type_def, &method) {
                module.bind_task_dispatch(id);
            }
            if asm == LAZY_CORLIB_ASM && is_task_invoke(&type_def, &method) {
                module.bind_task_invoke(id);
            }
            if asm == LAZY_CORLIB_ASM && is_task_run_put_off(&type_def, &method) {
                module.bind_task_run_put_off(id);
            }
            if asm == LAZY_CORLIB_ASM && is_task_taken_over(&type_def, &method) {
                module.bind_task_taken_over(id);
            }
            if let Some((ns, tn)) = key_type_name(assembly, &type_def) {
                index.insert(
                    name_key(assembly, &ns, &tn, &name, generic_arity, &params, return_type.as_ref()),
                    id,
                );
            }
            #[cfg(feature = "debug-names")]
            {
                let qualified = match module.type_full_name(type_id) {
                    Some(declaring) => alloc::format!("{declaring}.{name}"),
                    None => name.clone(),
                };
                let mut arg_names = Vec::new();
                if !method.is_static() {
                    arg_names.push(String::from("this"));
                }
                let mut declared = alloc::vec![String::new(); params.len()];
                for param in method.params() {
                    if let Ok(slot) = usize::try_from(param.sequence().wrapping_sub(1)) {
                        if let (Some(entry), Some(param_name)) = (declared.get_mut(slot), param.name())
                        {
                            *entry = String::from(param_name);
                        }
                    }
                }
                arg_names.extend(declared);
                module.set_method_debug(id, qualified, arg_names);
            }
            if name == ".cctor" && !is_generic_definition {
                module.add_static_ctor(id);
            }
            if overrides_finalize(
                &name,
                arg_count(&method),
                method.flags() & METHOD_VIRTUAL != 0,
                method.flags() & METHOD_NEWSLOT != 0,
            ) && !type_name.is_some_and(|name| name.namespace == "System" && name.name == "Object")
            {
                module.set_finalizer(type_id, id);
            }
            if method.flags() & METHOD_VIRTUAL != 0 {
                virtuals.push(VirtualMethod {
                    id,
                    name,
                    params,
                    newslot: method.flags() & METHOD_NEWSLOT != 0,
                    generic_arity,
                });
            } else if !method.is_static() && name != ".ctor" {
                nonvirtuals.push(VirtualMethod {
                    id,
                    name,
                    params,
                    newslot: false,
                    generic_arity,
                });
            }
            if token.0 == entry_token {
                entry = Some(id);
            }
        }
        type_virtuals.push(virtuals);
        type_nonvirtuals.push(nonvirtuals);
    }

    for ctor in assembly.custom_attribute_ctors() {
        if ctor.table() == MEMBER_REF {
            bcl_call_tokens.insert(ctor);
        }
    }

    bind_strings(assembly, module, asm, &string_tokens);
    bind_bcl_calls(
        assembly,
        module,
        asm,
        index,
        type_index,
        resolve_external,
        &bcl_call_tokens,
    );
    bind_array_defaults(assembly, module, asm, type_index, &field_index.enum_zeros, &newarr_tokens);
    bind_box_primitives(assembly, module, asm, &box_tokens);
    bind_generic_calls(assembly, module, asm, index, &generic_call_tokens);
    mark_value_type_ctors(module, asm, &newobj_tokens, &value_type_method_rows);
    mark_same_assembly_ctors(
        module,
        asm,
        &newobj_tokens,
        &list_ctor_rows,
    );
    bind_field_rva_data(assembly, module, asm, &ldtoken_field_tokens);
    bind_static_field_refs(assembly, module, asm, field_index, &static_field_ref_tokens);
    bind_instance_field_refs(
        assembly,
        module,
        asm,
        field_index,
        type_index,
        &instance_field_ref_tokens,
    );
    bind_type_names(assembly, module, asm, type_index, &ldtoken_type_tokens);
    classify_type_test_tokens(assembly, module, asm, type_index, &type_test_tokens);
    bind_type_sizes(assembly, module, asm, &value_type_tokens, &sizeof_tokens);
    resolve_struct_field_defaults(
        module,
        assembly,
        type_offset,
        type_index,
        &mut own_fields,
        &pending_static_structs,
    );
    build_field_layouts(
        module,
        assembly,
        asm,
        type_offset,
        type_index,
        &type_extends,
        &own_fields,
        field_index,
        &instance_field_keys,
    );
    build_vtables(
        module,
        assembly,
        type_offset,
        type_index,
        &type_extends,
        &type_virtuals,
    );
    let relisted = relisted_interface_keys(assembly, type_extends.len(), &type_interfaces);
    build_sig_methods(
        module,
        assembly,
        asm,
        type_offset,
        &type_extends,
        &type_virtuals,
        &type_nonvirtuals,
        &relisted,
    );
    bind_call_targets(module, assembly, asm, &callvirt_tokens, &methoddef_sigs);
    #[cfg(feature = "reflection")]
    {
        virtual_methods.retain(|token| module.resolve(asm, *token).is_none());
        bind_call_targets(module, assembly, asm, &virtual_methods, &methoddef_sigs);
    }
    let mut heir_base: Vec<Option<HeirBase>> = (0..type_extends.len()).map(|_| None).collect();
    for (local, extends) in type_extends.iter().enumerate() {
        if extends.table() == TYPE_SPEC {
            heir_base[local] = Some(HeirBase::Constructed(*extends));
        }
    }
    for _ in 0..type_extends.len() {
        let mut grew = false;
        for local in 0..type_extends.len() {
            if heir_base[local].is_some() {
                continue;
            }
            let Some(base_id) = base_type_id(type_extends[local], type_extends.len())
                .map(|base| (type_offset + base) as TypeId)
                .or_else(|| external_base_type_id(assembly, type_extends[local], type_index))
            else {
                continue;
            };
            let in_set = match (base_id as usize)
                .checked_sub(type_offset)
                .filter(|index| *index < type_extends.len())
            {
                Some(index) => heir_base[index].is_some(),
                None => heirs.iter().any(|heir| heir.type_id == base_id),
            };
            if in_set {
                heir_base[local] = Some(HeirBase::Relinked(base_id));
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    for (local, base) in heir_base.into_iter().enumerate() {
        let Some(base) = base else { continue };
        heirs.push(GenericBaseHeir {
            assembly: assembly.clone(),
            asm,
            type_id: (type_offset + local) as u32,
            base,
            own_field_keys: own_fields[local]
                .iter()
                .map(|(token, _, _)| instance_field_keys.get(&token.0).cloned())
                .collect(),
            own_fields: own_fields[local].clone(),
            virtuals: type_virtuals[local].clone(),
            nonvirtuals: type_nonvirtuals[local].clone(),
            relisted: relisted[local].clone(),
        });
    }
    bind_types(
        assembly,
        module,
        asm,
        type_offset,
        &type_extends,
        &type_is_value_type,
        type_index,
    );
    bind_interfaces(
        module,
        assembly,
        asm,
        type_offset,
        type_index,
        &type_interfaces,
    );
    record_custom_attributes(assembly, module, asm, type_index);
    record_field_offsets(module, assembly, type_offset, type_index);
    if let Some(method) = entry {
        module.bind_entry_assembly(asm);
        module.bind_entry_method(method);
    }
    entry
}

/// Binds each `ldstr` token to its `#US` string so the interpreter can materialize
/// it on the heap.
fn bind_strings(assembly: &Assembly, module: &mut Module, asm: u8, tokens: &BTreeSet<Token>) {
    let user_strings = assembly.image().user_strings();
    for token in tokens {
        if let Ok(blob) = user_strings.get(token.row()) {
            module.bind_string(asm, *token, &decode_user_string(blob));
        }
    }
}

/// Binds recognized BCL `call` tokens to runtime intrinsics. When `resolve_external`, a
/// `MemberRef` is first matched against `index` (so a cross-assembly call to a corlib-defined
/// method binds to the corlib's [`MethodId`]) before any intrinsic is considered. Otherwise --
/// or when the index has no match -- a recognized BCL member binds to its Rust intrinsic and
/// anything unrecognized is left unbound (it traps only if executed).
fn bind_bcl_calls(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    index: &NameIndex,
    type_index: &TypeNameIndex,
    resolve_external: bool,
    tokens: &BTreeSet<Token>,
) {
    let mut bound: BTreeMap<(usize, u16, bool), MethodId> = BTreeMap::new();
    for token in tokens {
        let Some(member) = assembly.member_ref(token.row()) else {
            continue;
        };
        let Some(method_name) = member.name() else {
            continue;
        };
        let parent = member.parent();
        let signature = member.method_signature();
        let params: &[SigType] = signature.as_ref().map_or(&[], |sig| &sig.parameters);
        let takes_this = signature.as_ref().is_some_and(|sig| sig.has_this);
        let arg_count = u16::try_from(params.len() + usize::from(takes_this)).unwrap_or(u16::MAX);

        if let Some(sig) = signature.as_ref() {
            if let (true, Some(fixed)) = (sig.is_vararg, sig.sentinel_index) {
                let target = match parent.table() {
                    METHOD_DEF => module.resolve(asm, parent),
                    TYPE_DEF | TYPE_REF => {
                        assembly.type_token_full_name(parent).and_then(|(namespace, type_name)| {
                            let key = name_key(
                                assembly,
                                &namespace,
                                &type_name,
                                method_name,
                                sig.generic_param_count,
                                &params[..fixed],
                                Some(&sig.return_type),
                            );
                            index.get(&key).copied()
                        })
                    }
                    _ => None,
                };
                if let Some(target) = target {
                    let var_types: Vec<u64> = params[fixed..]
                        .iter()
                        .map(|param| {
                            sigtype_to_type_handle(assembly, module, asm, param, type_index)
                                .unwrap_or(0)
                        })
                        .collect();
                    let total = usize::from(sig.has_this) + params.len();
                    let vararg_start = usize::from(sig.has_this) + fixed;
                    module.bind_token(asm, *token, target);
                    module.bind_vararg_site(
                        asm,
                        *token,
                        VarargSite {
                            total_args: u16::try_from(total).unwrap_or(u16::MAX),
                            vararg_start: u16::try_from(vararg_start).unwrap_or(0),
                            var_types,
                        },
                    );
                    continue;
                }
            }
        }

        if method_name == ".ctor" {
            if let [SigType::Object, SigType::IntPtr] = params {
                let declaring = assembly
                    .type_token_full_name(parent)
                    .and_then(|(namespace, name)| {
                        type_index.get(&type_key(&namespace, &name)).copied()
                    });
                module.mark_delegate_ctor(asm, *token, declaring);
                continue;
            }
        }

        if method_name == "Invoke" {
            let definition = if parent.table() == TYPE_SPEC {
                match assembly.type_spec_signature(parent) {
                    Some(SigType::GenericInst { definition, .. }) => match definition.as_ref() {
                        SigType::Class(token) | SigType::ValueType(token) => Some(*token),
                        _ => None,
                    },
                    _ => None,
                }
            } else {
                Some(parent)
            };
            let declared_by_a_delegate = match definition {
                Some(token) if token.table() == TYPE_DEF => assembly
                    .type_def(token.row())
                    .is_some_and(|type_def| is_delegate_type(assembly, type_def.extends())),
                Some(token) => assembly
                    .type_token_full_name(token)
                    .and_then(|(namespace, name)| {
                        type_index.get(&type_key(&namespace, &name)).copied()
                    })
                    .and_then(|type_id| module.type_base(type_id))
                    .is_some_and(|base| {
                        ["System.MulticastDelegate", "System.Delegate"]
                            .iter()
                            .any(|name| type_index.get(*name) == Some(&base))
                    }),
                None => false,
            };
            if declared_by_a_delegate {
                let count = u16::try_from(params.len()).unwrap_or(u16::MAX);
                module.mark_delegate_invoke(asm, *token, count);
                continue;
            }
        }

        let function = if parent.table() == TYPE_SPEC {
            let spec = assembly.type_spec_signature(parent);
            if matches!(spec, Some(lamella_metadata::SigType::GenericInst { .. })) {
                if spec.as_ref().is_some_and(monomorphize::mentions_parameter) {
                    bind_own_generic_member(
                        assembly,
                        module,
                        asm,
                        index,
                        spec.as_ref(),
                        method_name,
                        signature.as_ref().map_or(0, |sig| sig.generic_param_count),
                        params,
                        signature.as_ref().map(|sig| &sig.return_type),
                        *token,
                    );
                } else {
                    module.mark_unlowered_generic(asm, *token);
                }
                continue;
            }
            match method_name {
                ".ctor" => {
                    let rank = signature.as_ref().map_or(0, |sig| sig.parameters.len());
                    module.mark_md_array_ctor(asm, *token, u16::try_from(rank).unwrap_or(0));
                    if let Some(sig @ SigType::Array { .. }) = spec.as_ref() {
                        module.bind_cast_elem(asm, *token, cast_elem_of_sig(asm, sig));
                        bind_signature_elements(assembly, module, asm, type_index, sig);
                    }
                    continue;
                }
                "Get" => Some(intrinsic!(md_array_get)),
                "Set" => Some(intrinsic!(md_array_set)),
                "Address" => Some(intrinsic!(md_array_address)),
                _ => continue,
            }
        } else if parent.table() == TYPE_REF {
            let Some((parent_namespace, parent_name)) = assembly.type_token_full_name(parent) else {
                continue;
            };
            let parent_type = TypeName {
                namespace: &parent_namespace,
                name: &parent_name,
            };
            if resolve_external {
                let key = name_key(
                    assembly,
                    parent_type.namespace,
                    parent_type.name,
                    method_name,
                    signature.as_ref().map_or(0, |sig| sig.generic_param_count),
                    params,
                    signature.as_ref().map(|sig| &sig.return_type),
                );
                if let Some(&target) = index.get(&key) {
                    module.bind_token(asm, *token, target);
                    continue;
                }
                // A constructor is not looked for on the bases: a class does not inherit its base
                // class's constructors (ECMA-335 I.8.10.2), so a reference to one the named class
                // does not declare is left unbound and traps where it is called, where .NET throws
                // `MissingMethodException`.
                let inherited = if method_name == ".ctor" {
                    None
                } else {
                    bind_through_base_chain(module, index, type_index, parent_type, &key)
                };
                if let Some(target) = inherited {
                    module.bind_token(asm, *token, target);
                    continue;
                }
            }
            if let Some(params) = list_ctor(
                parent_type.namespace,
                parent_type.name,
                method_name,
                signature.as_ref(),
            ) {
                module.mark_list_ctor(asm, *token, params);
                continue;
            }
            bcl_intrinsic(
                parent_type.namespace,
                parent_type.name,
                method_name,
                signature.as_ref(),
            )
            .or_else(|| {
                if resolve_external {
                    None
                } else {
                    no_class_library_intrinsic(
                        parent_type.namespace,
                        parent_type.name,
                        method_name,
                        signature.as_ref(),
                    )
                }
            })
        } else {
            continue;
        };
        let Some((function, intr_id)) = function else {
            continue;
        };
        let id = match bound.get(&(function as usize, arg_count, takes_this)) {
            Some(&id) => id,
            None => {
                let id = module.add_intrinsic(asm, function, intr_id, arg_count);
                if takes_this {
                    module.mark_takes_this(id);
                }
                bound.insert((function as usize, arg_count, takes_this), id);
                id
            }
        };
        module.bind_token(asm, *token, id);
    }
}

/// Looks for the member `key` names on each type in the BASE CHAIN of `parent`, and returns the
/// first match -- the search ECMA-335 III.4.2 requires of `callvirt` when the class named by the
/// reference does not itself declare the member.
///
/// # How the key is re-aimed
///
/// [`name_key`] is `"{namespace}.{type}.{method}|{params}"`, so a key for one type becomes the key
/// for another by swapping the [`type_key`] prefix. That is done rather than re-encoding the
/// signature because re-encoding needs the referencing assembly and would be a SECOND spelling of a
/// rule the caller has already applied -- two spellings of one encoding is where they drift.
///
/// # Why the walk stops where it does
///
/// It follows `Module::type_base` until a type has no base, which is `System.Object`. A cycle would
/// hang, so the walk is bounded by the number of types the index holds: a base chain cannot be
/// longer than that without repeating, and repeating is the only way to exceed it.
///
/// Returns `None` -- leaving the token unbound, i.e. a loud `UnresolvedCall` at the call site -- when
/// the parent type is unknown, when the key does not carry the expected prefix, or when no type in
/// the chain declares a member of that name and signature. All three are the safe direction.
fn bind_through_base_chain(
    module: &Module,
    index: &NameIndex,
    type_index: &TypeNameIndex,
    parent: TypeName<'_>,
    key: &str,
) -> Option<MethodId> {
    let parent_key = type_key(parent.namespace, parent.name);
    let suffix = key.strip_prefix(parent_key.as_str())?;
    let mut current = *type_index.get(&parent_key)?;
    let mut names: BTreeMap<TypeId, &String> = BTreeMap::new();
    for (name, id) in type_index {
        names.insert(*id, name);
    }
    for _ in 0..type_index.len() {
        let Some(base) = module.type_base(current) else {
            return None;
        };
        if let Some(base_name) = names.get(&base) {
            let mut candidate = String::with_capacity(base_name.len() + suffix.len());
            candidate.push_str(base_name);
            candidate.push_str(suffix);
            if let Some(&target) = index.get(&candidate) {
                return Some(target);
            }
        }
        current = base;
    }
    None
}

/// Binds a `MemberRef` reached through the declaring type's OWN OPEN instantiation -- `List<!0>`
/// named from inside `List<T>` -- to that definition's own member.
///
/// # Why this is a lookup through the SAME index the `TypeRef` arm uses
///
/// The member being named is an ordinary `MethodDef` of an ordinary `TypeDef`, already loaded and
/// already in `index` -- method loading inserts every method under `name_key` before this pass runs.
/// The only thing the `TypeSpec` spelling changes is where the DECLARING TYPE's name comes from: the
/// `GenericInst`'s definition rather than the parent token itself. Everything after that is the
/// existing rule, so it is called rather than restated.
///
/// # What it deliberately does NOT do
///
/// It binds only what it can name. A definition token that is not a `TypeDef`/`TypeRef` this
/// assembly can spell, or a member the index does not hold, leaves the token UNBOUND -- and an
/// unbound call token is refused by the bake as an `UnresolvedCall`. That is the safe direction:
/// the failure of a missed bind here is loud, exactly as [`monomorphize`]'s synthetic tokens are.
///
/// A member with no body -- an interface's, or an abstract one, such as `IEqualityComparer<!0>::
/// Equals` named from inside `Dictionary<TKey, TValue>` -- is not in the index either, and is left
/// unbound on purpose. There is no body to name: a `callvirt` to it is answered by the dispatch key
/// [`bind_call_targets`] records for each `callvirt` token, which the bake accepts.
#[allow(clippy::too_many_arguments)]
fn bind_own_generic_member(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    index: &NameIndex,
    spec: Option<&lamella_metadata::SigType>,
    method_name: &str,
    generic_arity: u32,
    params: &[SigType],
    return_type: Option<&SigType>,
    token: Token,
) {
    let Some(lamella_metadata::SigType::GenericInst { definition, .. }) = spec else {
        return;
    };
    let definition_token = match definition.as_ref() {
        lamella_metadata::SigType::Class(token) | lamella_metadata::SigType::ValueType(token) => {
            *token
        }
        _ => return,
    };
    let Some((namespace, type_name)) = assembly.type_token_full_name(definition_token) else {
        return;
    };
    let key = name_key(assembly, &namespace, &type_name, method_name, generic_arity, params, return_type);
    if let Some(&target) = index.get(&key) {
        module.bind_token(asm, token, target);
    }
}

/// Binds recognized instantiated BCL generic-method calls (a `MethodSpec` operand) to their
/// intrinsics, and MARKS every other one as an unlowered generic.
///
/// # The recognized ones, and why dropping their type arguments is sound
///
/// `Array.Empty<T>()` and `Interlocked.CompareExchange<T>(..)` are bound to intrinsics that never
/// see `T`. That is correct for these two rather than correct in general: an empty array is the
/// same object whatever its element type, and the interchange is over a reference slot. **The list
/// is the statement that these are the ones where `T` does not reach a value**, which is the same
/// property that makes `Echo<T>(T) -> T` a vacuous test fixture, and it does not generalize to a
/// method whose body names `!!0`.
///
/// # Why everything else is MARKED rather than left to refuse itself
///
/// An unrecognized `MethodSpec` binds to nothing, so without the mark the bake refuses its call
/// site as an ordinary `UnresolvedCall` -- **the same violation a call to a method that does not
/// exist produces.** The program is safe, but by an ABSENCE OF A BINDING rather than by a refusal
/// anyone wrote, and the distinction between "this generic call is not lowered" and "this method is
/// missing" is then visible only to a reader who decodes the token's table byte.
///
/// That arrangement holds exactly as long as no code path can bind a `MethodSpec`, and
/// the method axis of [`monomorphize`] is one. So the mark is written here, at the one place that
/// knows the token is a generic call, and withdrawn per token AFTER the bind -- the same contract
/// the type axis has, so a PARTIAL lowering stops the bake by name on either axis.
fn bind_generic_calls(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    index: &NameIndex,
    tokens: &BTreeSet<Token>,
) {
    for token in tokens {
        if bind_recognized_generic_call(assembly, module, asm, index, *token) {
            continue;
        }
        if module.resolve(asm, *token).is_some() || bind_open_generic_call(assembly, module, asm, *token) {
            continue;
        }
        module.mark_unlowered_generic(asm, *token);
    }
}

/// Binds `token`, a `MethodSpec` whose arguments mention a type parameter, to the generic method itself, or to its dispatch
/// key where it has no body. `true` when it did.
///
/// `Inner<!!0>` named from inside `Outer<T>` is not a call that has to be lowered. No call runs the body that names it: each
/// runs a copy of `Outer<T>`'s body for its own arguments, and the copy has a token of its own in this one's place
/// ([`monomorphize`]). But an image keeps that body where a type's tables hold it, because `Outer<T>` is virtual, and a bake
/// refuses a call without a target. An open member reference is bound for the same reason ([`bind_own_generic_member`]).
fn bind_open_generic_call(assembly: &Assembly, module: &mut Module, asm: u8, token: Token) -> bool {
    let is_open = |arguments: Vec<SigType>| arguments.iter().any(monomorphize::mentions_parameter);
    if !assembly.method_spec_instantiation(token).is_some_and(is_open) {
        return false;
    }
    let Some(definition) = assembly.method_spec_method(token) else {
        return false;
    };
    if let Some(own) = module.resolve(asm, definition) {
        module.bind_token(asm, token, own);
        return true;
    }
    let method = Some(definition).filter(|definition| definition.table() == METHOD_DEF);
    let method = method.and_then(|definition| assembly.method(definition.row())).filter(Method::is_virtual);
    let Some((name, signature)) = method.and_then(|method| Some((method.name()?, method.signature()?))) else {
        return false;
    };
    let key = sig_encode(assembly, name, &signature.parameters, signature.generic_param_count, &[]);
    let arg_count = u16::try_from(signature.parameters.len() + 1).unwrap_or(u16::MAX);
    module.bind_call_target(asm, token, key, arg_count);
    true
}

/// The NON-GENERIC overload that serves an instantiated generic BCL call, as the declaring type,
/// the method name and the cross-assembly [`name_key`] the defining assembly registered it under.
///
fn recognized_generic_overload(
    assembly: &Assembly,
    token: Token,
) -> Option<(String, String, &'static str, String)> {
    let method_token = assembly.method_spec_method(token)?;
    if method_token.table() != MEMBER_REF {
        return None;
    }
    let member = assembly.member_ref(method_token.row())?;
    let parent = member.parent();
    if parent.table() != TYPE_REF {
        return None;
    }
    let (namespace, type_name) = assembly.type_token_full_name(parent)?;
    if namespace == "System.Runtime.CompilerServices"
        && type_name == "RuntimeHelpers"
        && member.name() == Some("GetSubArray")
    {
        let key = alloc::format!("{namespace}.{type_name}.GetSubArray|Class(System.Array),ValueType(System.Range),");
        return Some((namespace, type_name, "GetSubArray", key));
    }
    if namespace != "System" || type_name != "Array" || member.name() != Some("Reverse") {
        return None;
    }
    let params: Vec<SigType> = match member
        .method_signature()
        .as_ref()
        .map_or(0, |sig| sig.parameters.len())
    {
        1 => alloc::vec![SigType::Class(parent)],
        3 => alloc::vec![SigType::Class(parent), SigType::I4, SigType::I4],
        _ => return None,
    };
    let key = name_key(assembly, "System", "Array", "Reverse", 0, &params, None);
    Some((namespace, type_name, "Reverse", key))
}

/// The method that serves the generic call at `token` for every type argument, once the call is bound to it
/// ([`bind_recognized_generic_call`]). A copy of generic code that calls `Array.Reverse<T>` calls the same method as any other.
pub(crate) fn served_for_every_argument(module: &Module, assembly: &Assembly, asm: u8, token: Token) -> Option<MethodId> {
    let is_recognized = recognized_generic_overload(assembly, token).is_some() || recognized_intrinsic(assembly, token).is_some();
    module.resolve(asm, token).filter(|_| is_recognized)
}

/// The runtime's own method that serves an instantiated generic call of the class library, and its parameter count.
fn recognized_intrinsic(assembly: &Assembly, token: Token) -> Option<((IntrinsicFn, u32), u16)> {
    let method_token = assembly.method_spec_method(token).filter(|method| method.table() == MEMBER_REF)?;
    let member = assembly.member_ref(method_token.row())?;
    let parent = Some(member.parent()).filter(|parent| parent.table() == TYPE_REF)?;
    let (namespace, type_name) = assembly.type_token_full_name(parent)?;
    match (namespace.as_str(), type_name.as_str(), member.name()?) {
        ("System", "Array", "Empty") => Some((intrinsic!(array_empty), 0)),
        ("System.Threading", "Interlocked", "CompareExchange") => Some((intrinsic!(interlocked_compare_exchange), 3)),
        _ => None,
    }
}

/// Binds one `MethodSpec` if it names a generic BCL method that one method serves for every argument. `true` when it did.
fn bind_recognized_generic_call(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    index: &NameIndex,
    token: Token,
) -> bool {
    if let Some((_, _, _, key)) = recognized_generic_overload(assembly, token) {
        let Some(&target) = index.get(&key) else {
            return false;
        };
        module.bind_token(asm, token, target);
        return true;
    }
    let Some(((function, intr_id), arg_count)) = recognized_intrinsic(assembly, token) else {
        return false;
    };
    let id = module.add_intrinsic(asm, function, intr_id, arg_count);
    module.bind_token(asm, token, id);
    true
}

/// The parameter count of a `System.Collections.ArrayList` constructor, if this member is one,
/// so `newobj` can allocate an empty list. Always `None` without the collections capability.
#[cfg(feature = "collections")]
fn list_ctor(
    namespace: &str,
    type_name: &str,
    method: &str,
    signature: Option<&MethodSig>,
) -> Option<u16> {
    if namespace == "System.Collections"
        && matches!(type_name, "ArrayList" | "Hashtable" | "Stack" | "Queue")
        && method == ".ctor"
    {
        Some(u16::try_from(signature.map_or(0, |sig| sig.parameters.len())).unwrap_or(0))
    } else {
        None
    }
}

#[cfg(not(feature = "collections"))]
fn list_ctor(
    _namespace: &str,
    _type_name: &str,
    _method: &str,
    _signature: Option<&MethodSig>,
) -> Option<u16> {
    None
}

/// Whether a same-assembly (corlib-internal) `newobj` of this type's `.ctor` should allocate a
/// NATIVE list instead of running the type's managed constructor. **No type answers yes**, and the
/// rest of this comment is why the list must stay empty rather than why it happens to be.
///
/// NAMING `ArrayList` / `Hashtable` / `Stack` / `Queue` HERE WOULD BE A HALF-CONVERSION.
/// Marking the ctor gives corlib-internal code a native list -- an instance with no managed fields
/// -- while a corlib-internal CALL to `Add` still resolves to the type's own managed body, which
/// begins by reading `size`. So construction succeeded and the first field read trapped, and the
/// same method worked when a program called it (a program's calls bind to the `list_*` intrinsics,
/// so a program gets native+native and is consistent).
///
/// All four types are complete from-scratch managed implementations with zero `[RuntimeProvided]`,
/// and `ArrayList`'s own module comment says it *"overrides the native intrinsic ArrayList because
/// the corlib resolves ahead of it"*. So the managed body is the intended implementation and the
/// native list is the legacy path it supersedes. **StringBuilder is the precedent: it was de-marked
/// here when it became fully managed, and these four simply never were.**
///
/// Kept as a named predicate rather than deleted, because the marking mechanism it fed is still
/// live for anything that genuinely IS native-constructed, and a future half-conversion should have
/// this doc to read.
fn same_assembly_list_ctor(_namespace: &str, _type_name: &str) -> bool {
    false
}

#[cfg(test)]
mod same_assembly_list_ctor_tests {
    /// The four collection types are NOT marked for native same-assembly construction.
    ///
    /// THIS IS A DECISION TEST, NOT A BEHAVIOR TEST, AND THE DIFFERENCE IS WHY IT IS HERE. The
    /// defect it guards is DORMANT: `mark_same_assembly_ctors` only marks a ctor that the assembly
    /// actually `newobj`s, and no corlib code constructs a collection internally today. So a test
    /// that loads the corlib and inspects the marking passes whether or not the names are listed, so
    /// it measures nothing. Red-proving is what shows that; the test itself looks fine.
    ///
    /// What CAN be pinned is the decision. Re-adding a name here fails this, which is the moment to
    /// re-read why it was removed: the managed body and a native instance disagree about whether
    /// the object has fields, and construction succeeds before the first field read traps.
    #[test]
    fn the_managed_collections_are_not_marked_for_native_construction() {
        for type_name in ["ArrayList", "Hashtable", "Stack", "Queue"] {
            assert!(
                !super::same_assembly_list_ctor("System.Collections", type_name),
                "{type_name} is marked for native same-assembly construction again. Its corlib                  implementation is fully managed, so a corlib-internal `new` would allocate an                  instance with no managed fields while a corlib-internal call ran the managed body                  that reads them. If it is genuinely native-constructed now, its methods must bind                  to the intrinsics on the SAME-ASSEMBLY path too, not only the cross-assembly one."
            );
        }
    }
}


#[cfg(test)]
mod type_baseline_binding_tests {
    //! `System.Type`'s ECMA-335 1st-ed BCL-BASELINE members must reach an intrinsic on a build with
    //! NO reflection capability, and the member-lookup surface must not.

    /// Does this build bind `System.<class>::method` to an intrinsic at all? `class` is the one that
    /// declares the seam: `Type` for a member that is not virtual on .NET, `RuntimeType` for the
    /// override of an abstract or virtual one.
    fn binds(class: &str, method: &str) -> bool {
        super::bcl_intrinsic("System", class, method, None).is_some()
    }

    /// These members bind even when the reflection library is absent.
    #[test]
    fn the_bcl_baseline_of_system_type_binds_without_the_reflection_capability() {
        for (class, method) in [
            ("Type", "GetTypeFromHandle"),
            ("Type", "get_Name"),
            ("RuntimeType", "get_FullName"),
            ("RuntimeType", "get_BaseType"),
            ("Type", "get_IsValueType"),
            ("Type", "get_IsClass"),
            ("Type", "get_IsInterface"),
            ("Type", "get_IsArray"),
            ("Type", "get_IsPointer"),
            ("RuntimeType", "GetArrayRank"),
            ("RuntimeType", "GetElementType"),
            ("RuntimeType", "IsAssignableFrom"),
            ("RuntimeType", "get_IsGenericType"),
            ("RuntimeType", "get_IsGenericTypeDefinition"),
            ("RuntimeType", "get_ContainsGenericParameters"),
            ("Type", "op_Equality"),
            ("Type", "op_Inequality"),
            ("Type", "HandleEquals"),
            ("RuntimeType", "ToString"),
        ] {
            assert!(
                binds(class, method),
                "System.{class}::{method} does not reach an intrinsic in this build. It is BCL \
                 baseline -- Partition IV leaves it unmarked, so the Kernel Profile owes it with \
                 the reflection knob off -- and an unbound [RuntimeProvided] member does not fail: \
                 it keeps its placeholder body and answers null / false / 0."
            );
        }
    }

    /// The class library writes `==` and `!=` of its reflected members itself, so a reference to one that it does not
    /// declare binds to nothing, and the program that makes it is refused. In a program that runs without a class library
    /// every member is its token, and the operators of each class that has them in .NET compare those.
    #[cfg(feature = "reflection")]
    #[test]
    fn an_operator_of_a_reflected_member_does_not_bind_by_its_name() {
        let library = |class, method| super::bcl_intrinsic("System.Reflection", class, method, None).is_some();
        let alone = |class, method| super::no_class_library_intrinsic("System.Reflection", class, method, None).is_some();
        for operator in ["op_Equality", "op_Inequality"] {
            let members = ["MemberInfo", "MethodBase", "MethodInfo", "ConstructorInfo", "FieldInfo", "PropertyInfo", "EventInfo"];
            for class in members.into_iter().chain(["Assembly", "Module"]) {
                assert!(!library(class, operator) && alone(class, operator), "{class}::{operator}");
            }
            assert!(!alone("ParameterInfo", operator), ".NET gives that class no operators");
        }
        assert!(library("Assembly", "HandleEquals") && !library("PropertyInfo", "HandleEquals"));
    }

    /// And the other direction, which is what keeps the split a split rather than an ungating.
    /// These are exactly the members Partition IV marks, so they must be absent without the
    /// capability and present with it.
    #[test]
    fn the_member_lookup_surface_follows_the_reflection_capability() {
        for (class, method) in [
            ("RuntimeType", "get_Namespace"),
            ("RuntimeType", "get_Assembly"),
            ("RuntimeType", "get_Module"),
            ("Type", "get_IsAbstract"),
            ("Type", "get_IsPublic"),
            ("Type", "get_IsNotPublic"),
            ("RuntimeType", "GetFields"),
            ("RuntimeType", "GetMethods"),
            ("Type", "GetEventCustomAttributes"),
        ] {
            assert_eq!(
                binds(class, method),
                cfg!(feature = "reflection"),
                "System.{class}::{method} is a member Partition IV marks \"must be implemented if the \
                 Reflection library is present\", so it should bind exactly when this build has \
                 that capability and not otherwise."
            );
        }
    }

    /// A seam that moved to `RuntimeType` binds there only: an arm left under `Type` would bind
    /// nothing, as no member of that name is declared on Type with a body, or, for `ToString`, would
    /// stand in for Type's own managed body, which a class deriving from Type inherits.
    #[test]
    fn the_overridden_seams_bind_on_runtime_type_not_on_type() {
        for method in [
            "get_FullName",
            "get_BaseType",
            "GetArrayRank",
            "GetElementType",
            "IsAssignableFrom",
            "get_Namespace",
            "get_Assembly",
            "get_Module",
            "GetFields",
            "GetMethods",
            "ToString",
        ] {
            assert!(
                !binds("Type", method),
                "System.Type::{method} is abstract or virtual on .NET, so its seam is \
                 RuntimeType's override, and an arm under Type names no member with a body."
            );
        }
    }

    /// The members whose answer is Type's own managed body bind in neither class. `IsEnum` is
    /// .NET's `IsSubclassOf(typeof(Enum))`, which RuntimeType does not override, so it answers on
    /// both tiers over the seams that walk answers through; an arm would make it a seam again, and
    /// the AOT tier, which backs no such seam, would trap at the call.
    #[test]
    fn the_managed_type_members_bind_nowhere() {
        for method in ["get_IsEnum", "get_HasElementType", "IsInstanceOfType"] {
            for class in ["Type", "RuntimeType"] {
                assert!(
                    !binds(class, method),
                    "System.{class}::{method} is a managed body over other seams, not a seam itself."
                );
            }
        }
    }
}

/// Maps a recognized BCL member -- by declaring type, method name, and signature --
/// to a runtime intrinsic and its argument count. Returns `None` for anything not
/// implemented yet; that call stays unbound and only traps if executed.
/// The intrinsic a program loaded with NO class library binds a `System.Type` member to, where `Type`
/// itself binds none.
///
/// `System.Type` has .NET's abstract shape: the seams of its abstract and virtual members are the
/// overrides of `System.RuntimeType`, which a `callvirt` on a Type value dispatches as, and `IsEnum`
/// is a managed body of Type's own. The class library declares both, so a program loaded alone
/// reached neither: its reference to `System.Type::get_FullName` bound nothing and trapped. Every
/// Type value such a program holds is a runtime type, so each member binds to the override that
/// dispatch would reach, and `IsEnum` to the intrinsic that answers it. With a class library loaded
/// this is never asked: the reference binds to the class library's member and dispatches.
fn no_class_library_intrinsic(
    namespace: &str,
    type_name: &str,
    method: &str,
    signature: Option<&MethodSig>,
) -> Option<(IntrinsicFn, u32)> {
    #[cfg(feature = "reflection")]
    if namespace == "System.Reflection"
        && matches!(
            type_name,
            "MemberInfo" | "MethodBase" | "MethodInfo" | "ConstructorInfo" | "FieldInfo" | "PropertyInfo" | "EventInfo" | "Assembly" | "Module"
        )
    {
        match method {
            "op_Equality" => return Some(intrinsic!(reflect_handle_equals)),
            "op_Inequality" => return Some(intrinsic!(reflect_handle_not_equals)),
            _ => {}
        }
    }
    if (namespace, type_name) != ("System", "Type") {
        return None;
    }
    bcl_intrinsic(namespace, "RuntimeType", method, signature).or_else(|| match method {
        "get_IsEnum" => Some(intrinsic!(type_is_enum)),
        _ => None,
    })
}

/// String constructors can lack attributes and still require a signature match.
/// Compiled code uses RuntimeType.GetArrayRank's managed body for non-arrays.
/// The interpreter supplies the rank from the signature for both loaders.
fn intrinsic_by_name(declaring: TypeName<'_>, method: &str) -> bool {
    declaring.namespace == "System"
        && matches!((declaring.name, method), ("String", ".ctor") | ("RuntimeType", "GetArrayRank"))
}

fn bcl_intrinsic(
    namespace: &str,
    type_name: &str,
    method: &str,
    signature: Option<&MethodSig>,
) -> Option<(IntrinsicFn, u32)> {
    #[cfg(feature = "runtime-async")]
    if namespace == "System.Runtime.CompilerServices" && type_name == "AsyncWait" {
        return match method {
            "Suspend" => Some(intrinsic!(async_suspend)),
            "Resume" => Some(intrinsic!(async_resume)),
            _ => None,
        };
    }
    #[cfg(feature = "NETMFv4_4")]
    if namespace == "System.Text" {
        return extended::text_intrinsic(type_name, method, signature);
    }
    #[cfg(feature = "NETMFv4_4")]
    if namespace == "System.Collections" {
        return extended::collections_intrinsic(type_name, method, signature);
    }
    if namespace == "System.Runtime.CompilerServices"
        && type_name == "RuntimeHelpers"
    {
        if method == "InitializeArray" {
            return Some(intrinsic!(initialize_array));
        }
        if method == "get_OffsetToStringData" {
            let sig = signature?;
            if !sig.has_this && !sig.explicit_this && !sig.is_vararg
                && sig.generic_param_count == 0 && sig.parameters.is_empty()
                && sig.return_type == SigType::I4 && sig.required_modifiers.is_empty()
            {
                return Some(intrinsic!(runtime_helpers_offset_to_string_data));
            }
            return None;
        }
    }
    if namespace == "System.Reflection" && type_name == "MemberInfo" && method == "get_Name" {
        return Some(intrinsic!(type_get_name));
    }
    #[cfg(feature = "reflection")]
    if namespace == "System.Reflection" && type_name == "MemberInfo" && method == "get_DeclaringType"
    {
        return Some(intrinsic!(member_declaring_type));
    }
    #[cfg(feature = "reflection")]
    if namespace == "System.Reflection" && type_name == "Assembly" && method == "HandleEquals" {
        return Some(intrinsic!(reflect_handle_equals));
    }
    if namespace == "System.Reflection"
        && type_name == "MemberInfo"
        && method == "GetCustomAttributes"
    {
        return match parameters_of(signature) {
            [SigType::Boolean] => Some(intrinsic!(get_custom_attributes)),
            _ => None,
        };
    }
    #[cfg(feature = "reflection")]
    if namespace == "System.Reflection" && type_name == "MemberInfo" {
        match (method, parameters_of(signature)) {
            ("GetCustomAttributesCore", [_, SigType::Boolean]) => {
                return Some(intrinsic!(get_custom_attributes_of_type));
            }
            ("IsDefinedCore", [_, SigType::Boolean]) => return Some(intrinsic!(is_custom_attribute_defined)),
            _ => {}
        }
    }
    #[cfg(feature = "reflection")]
    if namespace == "System.Reflection" && type_name == "FieldInfo" {
        match (method, parameters_of(signature)) {
            ("GetValue" | "GetValueCore", [SigType::Object]) => {
                return Some(intrinsic!(field_get_value));
            }
            ("SetValue" | "SetValueCore", [SigType::Object, SigType::Object]) => {
                return Some(intrinsic!(field_set_value));
            }
            ("get_FieldType", []) => return Some(intrinsic!(member_get_type)),
            ("get_IsLiteral", []) => return Some(intrinsic!(field_is_literal)),
            ("get_IsStatic", []) => return Some(intrinsic!(field_is_static)),
            ("GetRawConstantValue", []) => return Some(intrinsic!(field_get_raw_constant)),
            _ => {}
        }
    }
    #[cfg(feature = "reflection")]
    if namespace == "System.Reflection"
        && (type_name == "MethodBase" || type_name == "MethodInfo")
        && (method == "Invoke" || method == "InvokeCore")
    {
        return Some(intrinsic!(method_invoke));
    }
    #[cfg(feature = "reflection")]
    if namespace == "System.Reflection" && type_name == "ConstructorInfo" && matches!(method, "Invoke" | "ConstructCore") {
        if let [SigType::SzArray(_)] = parameters_of(signature) {
            return Some(intrinsic!(constructor_invoke));
        }
    }
    #[cfg(feature = "reflection")]
    if namespace == "System.Reflection" && type_name == "MethodInfo" && method == "get_ReturnType" {
        return Some(intrinsic!(member_get_type));
    }
    #[cfg(feature = "reflection")]
    if namespace == "System.Reflection" && type_name == "MethodBase" {
        match method {
            "get_IsPublic" => return Some(intrinsic!(method_is_public)),
            "get_IsStatic" => return Some(intrinsic!(method_is_static)),
            "get_IsFinal" => return Some(intrinsic!(method_is_final)),
            "get_IsVirtual" => return Some(intrinsic!(method_is_virtual)),
            "get_IsAbstract" => return Some(intrinsic!(method_is_abstract)),
            "get_IsOpen" => return Some(intrinsic!(method_is_open)),
            "GetParameterCount" => return Some(intrinsic!(method_parameter_count)),
            "GetParameterType" => return Some(intrinsic!(method_parameter_type)),
            "ParametersAre" => return Some(intrinsic!(method_parameters_are)),
            "FirstMisfit" => return Some(intrinsic!(method_first_misfit)),
            "GetParameterName" => return Some(intrinsic!(method_parameter_name)),
            "SignatureTypeName" => return Some(intrinsic!(method_signature_type_name)),
            "GetParameterCustomAttributes" => {
                return Some(intrinsic!(method_parameter_custom_attributes));
            }
            "GetParameterRow" => return Some(intrinsic!(method_get_parameter_row)),
            _ => {}
        }
    }
    #[cfg(feature = "reflection")]
    if namespace == "System.Reflection" && type_name == "Assembly" {
        match method {
            "GetType" if matches!(parameters_of(signature), [SigType::String]) => {
                return Some(intrinsic!(assembly_get_type));
            }
            "get_FullName" => return Some(intrinsic!(assembly_full_name)),
            "get_EntryPoint" => return Some(intrinsic!(assembly_entry_point)),
            "GetTypes" => return Some(intrinsic!(assembly_get_types)),
            _ => {}
        }
    }
    #[cfg(feature = "reflection")]
    if namespace == "System.Reflection" && type_name == "RuntimeAssembly" {
        match (method, parameters_of(signature)) {
            ("GetTypeCore", [SigType::String]) => return Some(intrinsic!(assembly_get_type)),
            ("GetFullNameCore", []) => return Some(intrinsic!(assembly_full_name)),
            ("GetEntryPointCore", []) => return Some(intrinsic!(assembly_entry_point)),
            ("GetTypesCore", []) => return Some(intrinsic!(assembly_get_types)),
            ("GetCustomAttributesCore", [SigType::Boolean]) => return Some(intrinsic!(get_custom_attributes)),
            ("GetCustomAttributesCore", [_, SigType::Boolean]) => {
                return Some(intrinsic!(get_custom_attributes_of_type));
            }
            ("IsDefinedCore", [_, SigType::Boolean]) => return Some(intrinsic!(is_custom_attribute_defined)),
            _ => {}
        }
    }
    #[cfg(feature = "reflection")]
    if namespace == "System.Reflection" && type_name == "Module" && method == "get_Assembly" {
        return Some(intrinsic!(module_get_assembly));
    }
    #[cfg(feature = "reflection")]
    if namespace == "System.Reflection" && matches!(type_name, "Assembly" | "Module") {
        match (method, parameters_of(signature)) {
            ("GetCustomAttributes", [SigType::Boolean]) => return Some(intrinsic!(get_custom_attributes)),
            ("GetCustomAttributesCore", [_, SigType::Boolean]) => {
                return Some(intrinsic!(get_custom_attributes_of_type));
            }
            ("IsDefinedCore", [_, SigType::Boolean]) => return Some(intrinsic!(is_custom_attribute_defined)),
            _ => {}
        }
    }
    if namespace == "System" && type_name == "IntPtr" {
        match method {
            "FromRawValue" => return Some(intrinsic!(intptr_from_raw_value)),
            "ToRawValue" => return Some(intrinsic!(intptr_to_raw_value)),
            "get_Size" => return Some(intrinsic!(intptr_size)),
            _ => {}
        }
    }
    if namespace == "System" && type_name == "UIntPtr" {
        match method {
            "FromRawValue" => return Some(intrinsic!(intptr_from_raw_value)),
            "ToRawValue" => return Some(intrinsic!(intptr_to_raw_value)),
            "get_Size" => return Some(intrinsic!(intptr_size)),
            _ => {}
        }
    }
    if namespace == "System.Runtime.InteropServices" && type_name == "Marshal" {
        match method {
            "__AllocHGlobal" => return Some(intrinsic!(marshal_alloc_hglobal)),
            "__FreeHGlobal" => return Some(intrinsic!(marshal_free_hglobal)),
            "__ReadByte" => return Some(intrinsic!(marshal_read_byte)),
            "__ReadInt16" => return Some(intrinsic!(marshal_read_int16)),
            "__ReadInt32" => return Some(intrinsic!(marshal_read_int32)),
            "__ReadInt64" => return Some(intrinsic!(marshal_read_int64)),
            "__WriteByte" => return Some(intrinsic!(marshal_write_byte)),
            "__WriteInt16" => return Some(intrinsic!(marshal_write_int16)),
            "__WriteInt32" => return Some(intrinsic!(marshal_write_int32)),
            "__WriteInt64" => return Some(intrinsic!(marshal_write_int64)),
            "SizeOf" => return Some(intrinsic!(marshal_size_of)),
            _ => {}
        }
    }
    if namespace == "Lamella.Hardware" && type_name == "Mmio" {
        match method {
            "Read32" => return Some(intrinsic!(mmio_read32)),
            "Write32" => return Some(intrinsic!(mmio_write32)),
            "Read8" => return Some(intrinsic!(mmio_read8)),
            "Write8" => return Some(intrinsic!(mmio_write8)),
            "Read16" => return Some(intrinsic!(mmio_read16)),
            "Write16" => return Some(intrinsic!(mmio_write16)),
            _ => {}
        }
    }
    if namespace == "Lamella.Hardware" && type_name == "PinEvents" && method == "StartThread" {
        return Some(intrinsic!(pin_callback_thread));
    }
    #[cfg(feature = "board-buses")]
    if namespace == "Lamella.Hardware" && type_name == "BoardBuses" {
        match (method, parameters_of(signature)) {
            ("Length", [SigType::I4, SigType::I4]) => return Some(intrinsic!(board_buses_length)),
            ("Word", [SigType::I4, SigType::I4, SigType::I4]) => {
                return Some(intrinsic!(board_buses_word));
            }
            _ => {}
        }
    }
    if namespace == "Lamella.Runtime" && type_name == "ArrayAccess" {
        let sig = signature?;
        if sig.has_this || sig.explicit_this || sig.is_vararg || sig.generic_param_count != 0 {
            return None;
        }
        return match (method, sig.parameters.as_slice(), &sig.return_type) {
            ("ElementType", [SigType::Class(_)], SigType::Class(_)) => {
                Some(intrinsic!(array_element_type))
            }
            ("CanWriteAs", [SigType::Class(_), SigType::Class(_)], SigType::Boolean) => {
                Some(intrinsic!(array_can_write_as))
            }
            ("GetFlatValue", [SigType::Class(_), SigType::I4], SigType::Object) => {
                Some(intrinsic!(array_get_value))
            }
            ("SetFlatValue", [SigType::Class(_), SigType::Object, SigType::I4], SigType::Void) => {
                Some(intrinsic!(array_set_value))
            }
            _ => None,
        };
    }
    if namespace == "Lamella.Runtime" && type_name == "Clock" {
        match (method, parameters_of(signature)) {
            ("MonotonicMilliseconds", []) => return Some(intrinsic!(clock_monotonic_millis)),
            ("WallClockChanged", [SigType::I8, SigType::Boolean]) => {
                return Some(intrinsic!(clock_wall_changed));
            }
            ("SetTicks", [SigType::I8]) => return Some(intrinsic!(clock_set_ticks)),
            ("IsSet", []) => return Some(intrinsic!(clock_is_set)),
            _ => {}
        }
    }
    if namespace == "System.Diagnostics"
        && type_name == "DefaultTraceListener"
        && method == "DebugWrite"
    {
        return match parameters_of(signature) {
            [SigType::String] => Some(intrinsic!(debug_write)),
            _ => None,
        };
    }
    if namespace == "System" && type_name == "AppDomain" {
        match method {
            "DomainFriendlyName" => return Some(intrinsic!(app_domain_friendly_name)),
            #[cfg(feature = "reflection")]
            "DomainAssemblies" => return Some(intrinsic!(app_domain_assemblies)),
            _ => {}
        }
    }
    if namespace == "System.Threading" && type_name == "Thread" {
        match method {
            "StartThread" => return Some(intrinsic!(thread_start)),
            "GetCurrentThread" => return Some(intrinsic!(thread_current)),
            "ThreadFinished" => return Some(intrinsic!(thread_finished)),
            "JoinThread" => return Some(intrinsic!(thread_join)),
            "JoinThreadTimeout" => return Some(intrinsic!(thread_join_timeout)),
            "JoinTimedOut" => return Some(intrinsic!(monitor_wait_timed_out)),
            "YieldThread" => return Some(intrinsic!(thread_yield)),
            "SleepThread" => return Some(intrinsic!(thread_sleep)),
            _ => {}
        }
    }
    if namespace == "System.Threading" && type_name == "Monitor" {
        match method {
            "EnterLock" => return Some(intrinsic!(monitor_enter)),
            "ExitLock" => return Some(intrinsic!(monitor_exit)),
            "TryEnterLock" => return Some(intrinsic!(monitor_try_enter)),
            "IsEnteredLock" => return Some(intrinsic!(monitor_is_entered)),
            "TryEnterLockTimeout" => return Some(intrinsic!(monitor_try_enter_timeout)),
            "WaitLock" => return Some(intrinsic!(monitor_wait)),
            "WaitLockTimeout" => return Some(intrinsic!(monitor_wait_timeout)),
            "WaitTimedOut" => return Some(intrinsic!(monitor_wait_timed_out)),
            "PulseLock" => return Some(intrinsic!(monitor_pulse)),
            "PulseAllLock" => return Some(intrinsic!(monitor_pulse_all)),
            _ => {}
        }
    }
    if namespace == "System.Net.Sockets" && type_name == "Socket" {
        match method {
            "ConnectStart" => return Some(intrinsic!(socket_connect_start)),
            "ConnectPoll" => return Some(intrinsic!(socket_connect_poll)),
            "ListenStart" => return Some(intrinsic!(socket_listen)),
            "AcceptPoll" => return Some(intrinsic!(socket_accept)),
            "SendPoll" => return Some(intrinsic!(socket_send)),
            "ReceivePoll" => return Some(intrinsic!(socket_recv)),
            "SetRecvTimeout" => return Some(intrinsic!(socket_set_recv_timeout)),
            "LocalPort" => return Some(intrinsic!(socket_local_port)),
            "UdpMaxDatagram" => return Some(intrinsic!(socket_udp_max_datagram)),
            "CloseSocket" => return Some(intrinsic!(socket_close)),
            "UdpBind" => return Some(intrinsic!(socket_udp_bind)),
            "UdpSendTo" => return Some(intrinsic!(socket_udp_send_to)),
            "UdpReceiveFrom" => return Some(intrinsic!(socket_udp_recv_from)),
            _ => {}
        }
    }
    if namespace == "System.Net" && type_name == "Dns" {
        match method {
            "ResolveHost" => return Some(intrinsic!(dns_resolve_host)),
            _ => {}
        }
    }
    if namespace == "System.Net.NetworkInformation" && type_name == "NetworkInterface" {
        match method {
            "NetworkAvailable" => return Some(intrinsic!(net_is_available)),
            "InterfaceCount" => return Some(intrinsic!(net_iface_count)),
            "OperStatus" => return Some(intrinsic!(net_iface_oper_status)),
            "IfaceType" => return Some(intrinsic!(net_iface_type)),
            "IPv4" => return Some(intrinsic!(net_iface_ipv4)),
            "Ipv4Mask" => return Some(intrinsic!(net_iface_subnet)),
            "Ipv4Gateway" => return Some(intrinsic!(net_iface_gateway)),
            "IfaceFlags" => return Some(intrinsic!(net_iface_flags)),
            "ChangeCount" => return Some(intrinsic!(net_change_count)),
            _ => {}
        }
    }
    #[cfg(feature = "wifi")]
    if namespace == "Lamella.Net.WiFi" && type_name == "WiFiNative" {
        match method {
            "Radio" => return Some(intrinsic!(wifi_radio)),
            "JoinStart" => return Some(intrinsic!(wifi_join_start)),
            "JoinStored" => return Some(intrinsic!(wifi_join_stored)),
            "Disconnect" => return Some(intrinsic!(wifi_disconnect)),
            "State" => return Some(intrinsic!(wifi_state)),
            "RecordRead" => return Some(intrinsic!(wifi_record_read)),
            "RecordWrite" => return Some(intrinsic!(wifi_record_write)),
            "RecordSetBoot" => return Some(intrinsic!(wifi_record_set_boot)),
            "RecordClear" => return Some(intrinsic!(wifi_record_clear)),
            _ => {}
        }
    }
    if namespace == "System.Net.Security" && type_name == "TlsNative" {
        match method {
            "ClientConfig" => return Some(intrinsic!(tls_client_config)),
            "ClientConfigIdentity" => return Some(intrinsic!(tls_client_config_identity)),
            "CheckIdentity" => return Some(intrinsic!(tls_check_identity)),
            "ServerConfig" => return Some(intrinsic!(tls_server_config)),
            "ClientNew" => return Some(intrinsic!(tls_client_new)),
            "ServerNew" => return Some(intrinsic!(tls_server_new)),
            "Process" => return Some(intrinsic!(tls_process)),
            "WantsWrite" => return Some(intrinsic!(tls_wants_write)),
            "WriteTls" => return Some(intrinsic!(tls_write_tls)),
            "ReadTls" => return Some(intrinsic!(tls_read_tls)),
            "ReadPlain" => return Some(intrinsic!(tls_read_plain)),
            "WritePlain" => return Some(intrinsic!(tls_write_plain)),
            "PeerCert" => return Some(intrinsic!(tls_peer_cert)),
            "PeerAlert" => return Some(intrinsic!(tls_peer_alert)),
            "SessionFlags" => return Some(intrinsic!(tls_session_flags)),
            "CloseNotify" => return Some(intrinsic!(tls_close_notify)),
            "CloseTls" => return Some(intrinsic!(tls_close)),
            "DefaultStack" => return Some(intrinsic!(tls_default_stack)),
            _ => {}
        }
    }
    if namespace == "Lamella.Net.Time" && type_name == "NtsNative" {
        match method {
            "ClientConfigAlpn" => return Some(intrinsic!(tls_client_config_alpn)),
            "ClientNew" => return Some(intrinsic!(tls_client_new)),
            "Process" => return Some(intrinsic!(tls_process)),
            "WantsWrite" => return Some(intrinsic!(tls_wants_write)),
            "WriteTls" => return Some(intrinsic!(tls_write_tls)),
            "ReadTls" => return Some(intrinsic!(tls_read_tls)),
            "ReadPlain" => return Some(intrinsic!(tls_read_plain)),
            "WritePlain" => return Some(intrinsic!(tls_write_plain)),
            "CloseTls" => return Some(intrinsic!(tls_close)),
            "DefaultStack" => return Some(intrinsic!(tls_default_stack)),
            "AlpnIs" => return Some(intrinsic!(tls_alpn_is)),
            "ExporterKey" => return Some(intrinsic!(tls_exporter_key)),
            "DropKey" => return Some(intrinsic!(tls_drop_key)),
            "SivEncrypt" => return Some(intrinsic!(aead_siv_encrypt)),
            "SivDecrypt" => return Some(intrinsic!(aead_siv_decrypt)),
            "ImportKey" => return Some(intrinsic!(aead_import_key)),
            _ => {}
        }
    }
    #[cfg(feature = "varargs")]
    if namespace == "System" && type_name == "ArgIteratorNative" {
        match method {
            "Cookie" => return Some(intrinsic!(arg_iterator_cookie)),
            "RemainingCount" => return Some(intrinsic!(arg_iterator_remaining)),
            "GetArg" => return Some(intrinsic!(arg_iterator_get)),
            _ => {}
        }
    }
    if namespace == "System.IO" && type_name == "Path" && method == "GetTempPathCore" {
        return Some(intrinsic!(environment_temp_path));
    }
    if namespace == "System.IO" && type_name == "NativeFs" {
        match method {
            "Open" => return Some(intrinsic!(fs_open)),
            "Read" => return Some(intrinsic!(fs_read)),
            "Write" => return Some(intrinsic!(fs_write)),
            "Seek" => return Some(intrinsic!(fs_seek)),
            "Length" => return Some(intrinsic!(fs_length)),
            "SetLength" => return Some(intrinsic!(fs_set_length)),
            "Flush" => return Some(intrinsic!(fs_flush)),
            "Close" => return Some(intrinsic!(fs_close)),
            "FileExists" => return Some(intrinsic!(fs_file_exists)),
            "DirExists" => return Some(intrinsic!(fs_dir_exists)),
            "DeleteFile" => return Some(intrinsic!(fs_delete_file)),
            "CreateDir" => return Some(intrinsic!(fs_create_dir)),
            "DeleteDir" => return Some(intrinsic!(fs_delete_dir)),
            "Move" => return Some(intrinsic!(fs_move)),
            "List" => return Some(intrinsic!(fs_list)),
            _ => {}
        }
    }
    if namespace == "System.IO" && type_name == "NativeDrive" {
        match method {
            "Names" => return Some(intrinsic!(drive_names)),
            "Kind" => return Some(intrinsic!(drive_kind)),
            "TotalSize" => return Some(intrinsic!(drive_total_size)),
            "Format" => return Some(intrinsic!(drive_format)),
            "FileSystems" => return Some(intrinsic!(drive_filesystems)),
            "MountRemovableVolumes" => return Some(intrinsic!(drive_mount_removable)),
            _ => {}
        }
    }
    if namespace == "Lamella.IO" && type_name == "NativeStorage" {
        match method {
            "MountRam" => return Some(intrinsic!(storage_mount_ram)),
            "MountSdOverSpi" => return Some(intrinsic!(storage_mount_sd_over_spi)),
            "Unmount" => return Some(intrinsic!(storage_unmount)),
            "IsMounted" => return Some(intrinsic!(storage_is_mounted)),
            _ => {}
        }
    }
    if namespace == "nanoFramework.System.IO.FileSystem" && type_name == "NativeSdCard" {
        match method {
            "MountSdOverSpiBus" => return Some(intrinsic!(storage_mount_sd_over_spi_bus)),
            "Unmount" => return Some(intrinsic!(storage_unmount)),
            "IsMounted" => return Some(intrinsic!(storage_is_mounted)),
            _ => {}
        }
    }
    if namespace == "System.IO.Ports" && type_name == "NativeSerial" {
        match method {
            "Open" => return Some(intrinsic!(serial_open)),
            "Read" => return Some(intrinsic!(serial_read)),
            "Write" => return Some(intrinsic!(serial_write)),
            "BytesToRead" => return Some(intrinsic!(serial_bytes_to_read)),
            "BytesToWrite" => return Some(intrinsic!(serial_bytes_to_write)),
            "Flush" => return Some(intrinsic!(serial_flush)),
            "DiscardIn" => return Some(intrinsic!(serial_discard_in)),
            "DiscardOut" => return Some(intrinsic!(serial_discard_out)),
            "Close" => return Some(intrinsic!(serial_close)),
            _ => {}
        }
    }
    if namespace == "System" && type_name == "Environment" {
        match method {
            "get_TickCount" => return Some(intrinsic!(environment_tick_count)),
            "get_ProcessorCount" => return Some(intrinsic!(environment_processor_count)),
            "Exit" => return Some(intrinsic!(environment_exit)),
            "GetCommandLineCore" => return Some(intrinsic!(environment_get_command_line)),
            "GetCommandLineArgsCore" => return Some(intrinsic!(environment_get_command_line_args)),
            "HasEnvironment" => return Some(intrinsic!(environment_has_provider)),
            "UsesLineFeed" => return Some(intrinsic!(environment_uses_line_feed)),
            "GetEnvironmentEntries" => return Some(intrinsic!(environment_get_entries)),
            "GetOSVersionCore" => return Some(intrinsic!(environment_get_os_version)),
            // Older class libraries bind the public method directly.
            "GetEnvironmentVariable" | "GetEnvironmentVariableCore" => return Some(intrinsic!(environment_get_variable)),
            _ => {}
        }
    }
    if namespace != "System" {
        return None;
    }
    let base: Option<(IntrinsicFn, u32)> = match (type_name, method) {
        ("Console", "WriteLine") => console_write_line_overload(signature),
        ("Console", "SetNewLine") => Some(intrinsic!(console_set_new_line)),
        ("Console", "Write") => console_write_overload(signature),
        ("String", "Concat") => string_concat_overload(signature),
        ("String", "get_Length") => string_get_length_overload(signature),
        ("String", "get_Chars") => string_get_chars_overload(signature),
        ("String", "GetPinnableReference") => match parameters_of(signature) {
            [] => Some(intrinsic!(string_get_pinnable_reference)),
            _ => None,
        },
        ("String", ".ctor") => string_ctor_overload(signature),
        ("String", "op_Equality") => string_equals_overload(signature),
        ("String", "op_Inequality") => string_not_equals_overload(signature),
        ("String", "IsNullOrEmpty") => string_is_null_or_empty_overload(signature),
        ("String", "InternCore") => Some(intrinsic!(string_intern)),
        ("String", "IsInternedCore") => Some(intrinsic!(string_is_interned)),
        ("String", "Substring") => string_substring_overload(signature),
        ("String", "CreateFromChars") => match parameters_of(signature) {
            [SigType::SzArray(_), SigType::I4, SigType::I4] => Some(intrinsic!(string_create_from_chars)),
            _ => None,
        },
        ("Object", ".ctor") => object_ctor_overload(signature),
        ("Object", "GetHashCode") => match parameters_of(signature) {
            [] => Some(intrinsic!(object_get_hash_code)),
            _ => None,
        },
        ("ValueType", "GetHashCode") => match parameters_of(signature) {
            [] => Some(intrinsic!(value_type_get_hash_code)),
            _ => None,
        },
        ("Object", "ReferenceEquals") => match parameters_of(signature) {
            [SigType::Object, SigType::Object] => Some(intrinsic!(object_reference_equals)),
            _ => None,
        },
        ("Object", "Finalize") => Some(intrinsic!(object_ctor)),
        ("ValueType", "Equals") => match parameters_of(signature) {
            [SigType::Object] => Some(intrinsic!(value_type_equals)),
            _ => None,
        },
        ("ValueType", "FieldAt") => match parameters_of(signature) {
            [SigType::Object, SigType::I4, SigType::Object] => Some(intrinsic!(value_type_field_at)),
            _ => None,
        },
        ("Object", "GetType") => match parameters_of(signature) {
            [] => Some(intrinsic!(object_get_type)),
            _ => None,
        },
        ("Object", "MemberwiseClone") => match parameters_of(signature) {
            [] => Some(intrinsic!(object_memberwise_clone)),
            _ => None,
        },
        ("Exception", ".ctor") => Some(intrinsic!(exception_ctor)),
        ("Exception", "get_Message") => Some(intrinsic!(exception_get_message)),
        ("Exception", "RuntimeMessage") => Some(intrinsic!(exception_runtime_message)),
        ("Exception", "RuntimeInnerException") => Some(intrinsic!(exception_runtime_inner_exception)),
        #[cfg(feature = "exceptions")]
        ("TypeInitializationException", "RuntimeTypeName") => {
            Some(intrinsic!(type_initialization_exception_runtime_type_name))
        }
        #[cfg(feature = "finalizers")]
        ("GC", "SuppressFinalize") => Some(intrinsic!(suppress_finalize)),
        #[cfg(feature = "finalizers")]
        ("GC", "ReRegisterForFinalize") => Some(intrinsic!(reregister_finalize)),
        #[cfg(feature = "gc")]
        ("GC", "Collect") => match parameters_of(signature) {
            [] => Some(intrinsic!(gc_collect)),
            _ => None,
        },
        #[cfg(feature = "finalizers")]
        ("GC", "WaitForPendingFinalizers") => Some(intrinsic!(wait_for_pending_finalizers)),
        #[cfg(feature = "gc")]
        ("WeakReference", "MakeWeakCell") => Some(intrinsic!(weak_make_cell)),
        #[cfg(feature = "gc")]
        ("WeakReference", "ReadWeakCell") => Some(intrinsic!(weak_read_cell)),
        #[cfg(feature = "gc")]
        ("WeakReference", "WriteWeakCell") => Some(intrinsic!(weak_write_cell)),
        ("Type", "GetTypeFromHandle") => Some(intrinsic!(type_from_handle)),
        ("Type", "get_Name") => Some(intrinsic!(type_get_name)),
        ("RuntimeType", "get_FullName") => Some(intrinsic!(type_get_full_name)),
        #[cfg(feature = "reflection")]
        ("RuntimeType", "get_Namespace") => Some(intrinsic!(type_get_namespace)),
        #[cfg(feature = "reflection")]
        ("RuntimeType", "get_Assembly") => Some(intrinsic!(type_get_assembly)),
        #[cfg(feature = "reflection")]
        ("RuntimeType", "get_Module") => Some(intrinsic!(type_get_module)),
        ("RuntimeType", "get_BaseType") => Some(intrinsic!(type_get_base_type)),
        ("Type", "get_IsValueType") => Some(intrinsic!(type_is_value_type)),
        ("Type", "get_IsClass") => Some(intrinsic!(type_is_class)),
        ("Type", "get_IsInterface") => Some(intrinsic!(type_is_interface)),
        #[cfg(feature = "reflection")]
        ("Type", "get_IsAbstract") => Some(intrinsic!(type_is_abstract)),
        #[cfg(feature = "reflection")]
        ("Type", "get_IsPublic") => Some(intrinsic!(type_is_public)),
        #[cfg(feature = "reflection")]
        ("Type", "get_IsNotPublic") => Some(intrinsic!(type_is_not_public)),
        ("Type", "get_IsArray") => Some(intrinsic!(type_is_array)),
        ("Type", "get_IsPointer") => Some(intrinsic!(type_is_pointer)),
        ("RuntimeType", "GetArrayRank") => Some(intrinsic!(type_get_array_rank)),
        ("RuntimeType", "GetElementType") => Some(intrinsic!(type_get_element_type)),
        ("RuntimeType", "IsAssignableFrom") => Some(intrinsic!(type_is_assignable_from)),
        ("RuntimeType", "get_IsGenericType") => Some(intrinsic!(type_is_generic_type)),
        ("RuntimeType", "get_IsGenericTypeDefinition") => Some(intrinsic!(type_is_generic_type_definition)),
        ("RuntimeType", "get_ContainsGenericParameters") => Some(intrinsic!(type_contains_generic_parameters)),
        ("Type", "op_Equality") => Some(intrinsic!(reflect_handle_equals)),
        ("Type", "op_Inequality") => Some(intrinsic!(reflect_handle_not_equals)),
        ("Type", "HandleEquals") => Some(intrinsic!(reflect_handle_equals)),
        ("RuntimeType", "ToString") => to_string_overload(intrinsic!(object_to_string), signature),
        #[cfg(feature = "reflection")]
        ("Type", "GetField") => match parameters_of(signature) {
            [SigType::String] | [SigType::String, _] => Some(intrinsic!(type_get_field)),
            _ => None,
        },
        #[cfg(feature = "reflection")]
        ("RuntimeType", "GetFields" | "FieldsNamed") => Some(intrinsic!(type_get_fields)),
        #[cfg(feature = "reflection")]
        ("RuntimeType", "GetMethods" | "MethodsNamed") => Some(intrinsic!(type_get_methods)),
        #[cfg(feature = "reflection")]
        ("Type", "GetAccessorPairs") => Some(intrinsic!(type_get_accessors)),
        #[cfg(feature = "reflection")]
        ("Type", "GetMethod") => match parameters_of(signature) {
            [SigType::String] | [SigType::String, _] => Some(intrinsic!(type_get_method)),
            _ => None,
        },
        #[cfg(feature = "reflection")]
        ("Type", "GetProperty") => match parameters_of(signature) {
            [SigType::String] | [SigType::String, _] => Some(intrinsic!(type_get_property)),
            _ => None,
        },
        #[cfg(feature = "reflection")]
        ("Type", "GetPropertyCustomAttributes") => Some(intrinsic!(type_property_custom_attributes)),
        #[cfg(feature = "reflection")]
        ("Type", "GetEventCustomAttributes") => Some(intrinsic!(type_event_custom_attributes)),
        #[cfg(feature = "reflection")]
        ("Type", "GetPropertyRow") => Some(intrinsic!(type_get_property_row)),
        #[cfg(feature = "reflection")]
        ("Type", "GetEventRow") => Some(intrinsic!(type_get_event_row)),
        #[cfg(feature = "reflection")]
        ("Type", "GetConstructor" | "GetConstructorCore") => match parameters_of(signature) {
            [SigType::SzArray(_)] => Some(intrinsic!(type_get_constructor)),
            _ => None,
        },
        #[cfg(feature = "reflection")]
        ("Activator", "CreateInstance") => match parameters_of(signature) {
            [_] => Some(intrinsic!(activator_create_instance)),
            _ => None,
        },
        #[cfg(feature = "reflection")]
        ("Activator", "CreateInstanceCore") => match parameters_of(signature) {
            [_] => Some(intrinsic!(activator_create_instance)),
            _ => None,
        },
        ("Enum", "Parse") => Some(intrinsic!(enum_parse)),
        ("Enum", "ToObjectCore") => Some(intrinsic!(enum_to_object_core)),
        ("Enum", "IsDefined") => Some(intrinsic!(enum_is_defined)),
        ("Enum", "GetName") => Some(intrinsic!(enum_get_name)),
        ("Enum", "GetNames") => Some(intrinsic!(enum_get_names)),
        ("Enum", "GetValues") => Some(intrinsic!(enum_get_values)),
        ("Enum", "Format") => Some(intrinsic!(enum_format)),
        ("Enum", "HasFlag") => Some(intrinsic!(enum_has_flag)),
        ("Enum", "ToString") => match parameters_of(signature) {
            [SigType::String] => Some(intrinsic!(enum_to_string_format)),
            _ => None,
        },
        ("Array", "get_Length") => Some(intrinsic!(md_array_length)),
        ("Array", "GetLength") => Some(intrinsic!(md_array_get_length)),
        ("Array", "get_Rank") => Some(intrinsic!(array_rank)),
        ("Array", "ClearCore") => Some(intrinsic!(array_clear_range)),
        ("Array", "CopyCore") => Some(intrinsic!(array_copy_range)),
        ("Array", "GetValue") => match parameters_of(signature) {
            [SigType::I4] => Some(intrinsic!(array_get_value)),
            _ => None,
        },
        ("Array", "SetValue") => match parameters_of(signature) {
            [SigType::Object, SigType::I4] => Some(intrinsic!(array_set_value)),
            _ => None,
        },
        ("Array", "Clone") => match parameters_of(signature) {
            [] => Some(intrinsic!(array_clone)),
            _ => None,
        },
        ("Array", "CloneRange") => Some(intrinsic!(array_clone_range)),
        ("Array", "CreateInstanceCore") => match parameters_of(signature) {
            [SigType::Class(_), SigType::I4] => Some(intrinsic!(array_create_instance)),
            _ => None,
        },
        ("Buffer", "BlockCopyInternal") => match parameters_of(signature) {
            [SigType::Class(_), SigType::I4, SigType::Class(_), SigType::I4, SigType::I4] => {
                Some(intrinsic!(buffer_block_copy))
            }
            _ => None,
        },
        ("Buffer", "ByteLengthInternal") => match parameters_of(signature) {
            [SigType::Class(_)] => Some(intrinsic!(buffer_byte_length)),
            _ => None,
        },
        ("Int32", "ToString") => to_string_overload(intrinsic!(int32_to_string), signature),
        ("Byte" | "SByte" | "Int16" | "UInt16", "ToString") => {
            to_string_overload(intrinsic!(int32_to_string), signature)
        }
        ("Boolean", "ToString") => to_string_overload(intrinsic!(boolean_to_string), signature),
        ("Char", "ToString") => to_string_overload(intrinsic!(char_to_string), signature),
        ("Int64", "ToString") => to_string_overload(intrinsic!(int64_to_string), signature),
        #[cfg(feature = "float")]
        ("Double", "ToString") => to_string_overload(intrinsic!(double_to_string), signature),
        #[cfg(feature = "float")]
        ("Double", "ToFixed") => match parameters_of(signature) {
            [SigType::R8, SigType::I4] => Some(intrinsic!(double_to_fixed)),
            _ => None,
        },
        #[cfg(feature = "float")]
        ("Double", "ToExponential") => match parameters_of(signature) {
            [SigType::R8, SigType::I4, SigType::Boolean] => Some(intrinsic!(double_to_exponential)),
            _ => None,
        },
        #[cfg(feature = "float")]
        ("Double", "ParseValid") => match parameters_of(signature) {
            [SigType::String] => Some(intrinsic!(double_parse)),
            _ => None,
        },
        #[cfg(feature = "float")]
        ("Single", "ToString") => to_string_overload(intrinsic!(single_to_string), signature),
        #[cfg(feature = "float")]
        ("Single", "ToFixed") => match parameters_of(signature) {
            [SigType::R4, SigType::I4] => Some(intrinsic!(single_to_fixed)),
            _ => None,
        },
        #[cfg(feature = "float")]
        ("Single", "ToExponential") => match parameters_of(signature) {
            [SigType::R4, SigType::I4, SigType::Boolean] => Some(intrinsic!(single_to_exponential)),
            _ => None,
        },
        #[cfg(feature = "float")]
        ("Single", "ParseValid") => match parameters_of(signature) {
            [SigType::String] => Some(intrinsic!(single_parse)),
            _ => None,
        },
        ("Object", "ToString") => to_string_overload(intrinsic!(object_to_string), signature),
        ("Delegate", "Combine") => Some(intrinsic!(delegate_combine)),
        ("Delegate", "Remove") => Some(intrinsic!(delegate_remove)),
        ("Delegate", "op_Equality") | ("MulticastDelegate", "op_Equality") => {
            Some(intrinsic!(delegate_equals))
        }
        ("Delegate", "op_Inequality") | ("MulticastDelegate", "op_Inequality") => {
            Some(intrinsic!(delegate_not_equals))
        }
        ("Delegate" | "MulticastDelegate", "Equals") => match parameters_of(signature) {
            [SigType::Object] => Some(intrinsic!(delegate_equals_object)),
            _ => None,
        },
        ("Delegate" | "MulticastDelegate", "GetHashCode") => match parameters_of(signature) {
            [] => Some(intrinsic!(delegate_get_hash_code)),
            _ => None,
        },
        ("Delegate", "Clone") => match parameters_of(signature) {
            [] => Some(intrinsic!(delegate_clone)),
            _ => None,
        },
        ("Delegate", "TargetOf") => match parameters_of(signature) {
            [SigType::Class(_)] => Some(intrinsic!(delegate_target)),
            _ => None,
        },
        ("Delegate", "Entries") => match parameters_of(signature) {
            [SigType::Class(_), SigType::SzArray(_)] => Some(intrinsic!(delegate_entries)),
            _ => None,
        },
        ("DateTime", "NowTicks") => match parameters_of(signature) {
            [] => Some(intrinsic!(datetime_now_ticks)),
            _ => None,
        },
        #[cfg(feature = "float")]
        ("BitConverter", "DoubleToInt64Bits") => match parameters_of(signature) {
            [SigType::R8] => Some(intrinsic!(bitconverter_double_to_int64_bits)),
            _ => None,
        },
        #[cfg(feature = "float")]
        ("BitConverter", "Int64BitsToDouble") => match parameters_of(signature) {
            [SigType::I8] => Some(intrinsic!(bitconverter_int64_bits_to_double)),
            _ => None,
        },
        #[cfg(feature = "float")]
        ("BitConverter", "SingleToInt32Bits") => match parameters_of(signature) {
            [SigType::R4] => Some(intrinsic!(bitconverter_single_to_int32_bits)),
            _ => None,
        },
        #[cfg(feature = "float")]
        ("BitConverter", "Int32BitsToSingle") => match parameters_of(signature) {
            [SigType::I4] => Some(intrinsic!(bitconverter_int32_bits_to_single)),
            _ => None,
        },
        ("Decimal", "op_Addition") => decimal_binary_op(intrinsic!(decimal_add), signature),
        ("Decimal", "op_Subtraction") => decimal_binary_op(intrinsic!(decimal_subtract), signature),
        ("Decimal", "op_Multiply") => decimal_binary_op(intrinsic!(decimal_multiply), signature),
        ("Decimal", "op_Division") => decimal_binary_op(intrinsic!(decimal_divide), signature),
        ("Decimal", "op_Modulus") => decimal_binary_op(intrinsic!(decimal_remainder), signature),
        ("Decimal", "DecAdd") => decimal_binary_op(intrinsic!(decimal_add), signature),
        ("Decimal", "DecSub") => decimal_binary_op(intrinsic!(decimal_subtract), signature),
        ("Decimal", "DecMul") => decimal_binary_op(intrinsic!(decimal_multiply), signature),
        ("Decimal", "DecDiv") => decimal_binary_op(intrinsic!(decimal_divide), signature),
        ("Decimal", "DecRem") => decimal_binary_op(intrinsic!(decimal_remainder), signature),
        ("Decimal", "Compare") => decimal_binary_op(intrinsic!(decimal_compare), signature),
        #[cfg(feature = "float")]
        ("Decimal", "FromDouble") => match parameters_of(signature) {
            [SigType::R8] => Some(intrinsic!(decimal_from_double)),
            _ => None,
        },
        #[cfg(feature = "float")]
        ("Decimal", "ToDouble") => match parameters_of(signature) {
            [SigType::ValueType(_)] => Some(intrinsic!(decimal_to_double)),
            _ => None,
        },
        _ => None,
    };
    if base.is_some() {
        return base;
    }
    #[cfg(any(feature = "NETMFv4_4", feature = "text", feature = "collections", feature = "float"))]
    {
        extended::extended_intrinsic(type_name, method, signature)
    }
    #[cfg(not(any(feature = "NETMFv4_4", feature = "text", feature = "collections", feature = "float")))]
    {
        None
    }
}

/// `System.Object..ctor()` -- the base constructor every constructor chains to; a
/// no-op intrinsic (it takes only `this`).
fn object_ctor_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
    match parameters_of(signature) {
        [] => Some(intrinsic!(object_ctor)),
        _ => None,
    }
}

/// [`default_field_value`], plus the one value type whose zero is NOT a null reference: an ENUM.
///
/// An enum IS its underlying integral type (ECMA-335 II.14.3), so a field of enum type that nobody
/// assigns holds that type's zero -- which is the whole reason C# needs no initializer for
/// `private Sampling _mode;` and emits CS0649 as a warning rather than an error. Left as null it
/// fails in both directions at once: `_mode == Sampling.Skipped` compares a null against an
/// `Int32(0)` and answers FALSE with nothing reported, and `(int)_mode` traps on `conv.i4`. The
/// silent half is the dangerous one -- a driver reads "this is not Skipped" for a field that is.
///
/// A non-enum value type gets a PLACEHOLDER null here and its real zero later: that zero is a zero
/// INSTANCE of the struct, so it does not exist until the struct's field layout does, which is
/// after every type in the assembly has been added. [`pending_struct_field_type`] marks the slot
/// and [`resolve_struct_field_defaults`] fills it in. A numeric zero would be a different wrong
/// answer rather than a fix, which is why the placeholder is null and not `Int32(0)`.
fn default_field_value_of(
    assembly: &Assembly,
    signature: Option<SigType>,
    enum_zeros: &BTreeMap<String, Value>,
) -> Value {
    if let Some(SigType::ValueType(token)) = signature {
        if let Some(zero) = enum_zero_of(assembly, token, enum_zeros) {
            return zero;
        }
    }
    default_field_value(signature)
}

/// The zero of the enum `token` names, in `assembly`, if it names one.
///
/// A type the assembly declares answers for itself: another assembly can declare its name as a struct,
/// or as an enum of another width, and the index holds one entry per name. A reference is found by
/// that entry, the same qualified name `index_enum_zeros` wrote -- a NESTED enum's included, whose row
/// alone names no enclosing type -- so a corlib enum a program's field names is found by the entry the
/// corlib's own walk left behind.
fn enum_zero_of(assembly: &Assembly, token: Token, enum_zeros: &BTreeMap<String, Value>) -> Option<Value> {
    if token.table() == TYPE_DEF {
        let type_def = assembly.type_def(token.row())?;
        return is_enum_type(assembly, type_def.extends()).then(|| enum_zero_of_definition(&type_def));
    }
    enum_zeros.get(&type_index_key(assembly, token)?).cloned()
}

/// The zero of an enum's storage, read from its definition.
fn enum_zero_of_definition(type_def: &lamella_metadata::TypeDef<'_>) -> Value {
    let underlying = type_def
        .fields()
        .find(|field| !field.is_static())
        .and_then(|field| field.signature());
    match default_field_value(underlying) {
        Value::Null => Value::Int32(0),
        zero => zero,
    }
}

/// Record every enum this assembly DECLARES against the zero its storage takes, so a field typed
/// with one gets that zero rather than a null reference. Runs before the field walk, because a
/// field may name a type declared later in the same assembly.
fn index_enum_zeros(assembly: &Assembly, enum_zeros: &mut BTreeMap<String, Value>) {
    for type_def in assembly.type_defs() {
        if !is_enum_type(assembly, type_def.extends()) {
            continue;
        }
        let Some((namespace, name)) = key_type_name(assembly, &type_def) else {
            continue;
        };
        let zero = enum_zero_of_definition(&type_def);
        enum_zeros.insert(alloc::format!("{namespace}.{name}"), zero);
    }
}

/// The zero value a freshly allocated instance field of this signature holds
/// (ECMA-335 III.4.21 zero-initializes instances): the numeric zero of its width,
/// or null for a reference.
///
/// A STRUCT signature answers null here too, and that answer is a PLACEHOLDER rather than the
/// final zero -- a struct's zero is a zero instance, which needs a field layout that does not
/// exist this early. Every caller pairs this with [`pending_struct_field_type`] so the slot is
/// revisited; a caller that does not would ship the null, which is the defect this pairing exists
/// to prevent.
fn default_field_value(signature: Option<SigType>) -> Value {
    match signature {
        Some(SigType::IntPtr | SigType::UIntPtr | SigType::Pointer(_)) => Value::NativeInt(0),
        Some(SigType::I8 | SigType::U8) => Value::Int64(0),
        #[cfg(feature = "float")]
        Some(SigType::R4) => Value::Single(0.0),
        #[cfg(feature = "float")]
        Some(SigType::R8) => Value::Float(0.0),
        Some(
            SigType::Boolean
            | SigType::Char
            | SigType::I1
            | SigType::U1
            | SigType::I2
            | SigType::U2
            | SigType::I4
            | SigType::U4,
        ) => Value::Int32(0),
        _ => Value::Null,
    }
}

/// The value type a field's zero is still WAITING on, or `None` when the zero is already final.
///
/// A struct-typed field is the one case [`default_field_value`] cannot answer: its zero is a zero
/// INSTANCE of that struct, and no instance layout exists until every type has been added. It is
/// exactly the pair (a null default, a `ValueType` signature) -- an ENUM-typed field has already
/// been given its underlying zero by [`default_field_value_of`], so it does not reach here.
fn pending_struct_field_type(default: &Value, signature: Option<SigType>) -> Option<Token> {
    match (default, signature) {
        (Value::Null, Some(SigType::ValueType(token))) => Some(token),
        _ => None,
    }
}

/// A zero INSTANCE of the value type `value_type` names, or `None` while it is not yet knowable.
///
/// A struct declared in THIS assembly is being resolved in the same pass, so it is usable only once
/// none of its own fields are still pending -- which is what makes the fixed point converge from
/// the innermost struct outward. A struct in another assembly (corlib's `Decimal` or `DateTime`,
/// named by a program's `TypeRef`) is already fully loaded, so its layout is final.
fn struct_field_zero(
    module: &Module,
    assembly: &Assembly,
    type_offset: usize,
    type_index: &TypeNameIndex,
    own_fields: &[Vec<(Token, Value, Option<Token>)>],
    value_type: Token,
) -> Option<Value> {
    let global = type_index.get(&type_index_key(assembly, value_type)?).copied()?;
    if let Some(local) =
        (global as usize).checked_sub(type_offset).filter(|&index| index < own_fields.len())
    {
        if own_fields[local].iter().any(|(_, _, pending)| pending.is_some()) {
            return None;
        }
        let fields: Vec<Value> =
            own_fields[local].iter().map(|(_, default, _)| default.clone()).collect();
        return Some(Value::Struct(fields.into_boxed_slice()));
    }
    Some(Value::Struct(module.type_field_defaults(global)?.into_boxed_slice()))
}

/// Replaces every struct-typed field's placeholder zero with a zero INSTANCE of that struct, now
/// that every type in this assembly has been added. ECMA-335 III.4.21 zero-initializes an instance,
/// and a struct field's zero is a zeroed struct rather than a null reference -- left null, a
/// `decimal` field reaching an intrinsic traps and a `DateTime` one answers wrongly.
///
/// Iterates to a fixed point because a struct field's type can itself have struct fields, and each
/// round resolves at least the shallowest unresolved level. A struct cannot contain itself, so the
/// nesting is finite; the round bound is what makes malformed cyclic metadata terminate instead of
/// looping. A field whose type never resolves keeps its null, which is what it had before.
fn resolve_struct_field_defaults(
    module: &mut Module,
    assembly: &Assembly,
    type_offset: usize,
    type_index: &TypeNameIndex,
    own_fields: &mut [Vec<(Token, Value, Option<Token>)>],
    pending_statics: &[(usize, Token)],
) {
    for _round in 0..=own_fields.len() {
        let mut resolved: Vec<(usize, usize, Value)> = Vec::new();
        for (local, fields) in own_fields.iter().enumerate() {
            for (index, (_, _, pending)) in fields.iter().enumerate() {
                let Some(value_type) = *pending else { continue };
                if let Some(zero) = struct_field_zero(
                    module,
                    assembly,
                    type_offset,
                    type_index,
                    own_fields,
                    value_type,
                ) {
                    resolved.push((local, index, zero));
                }
            }
        }
        if resolved.is_empty() {
            break;
        }
        for (local, index, zero) in resolved {
            own_fields[local][index].1 = zero;
            own_fields[local][index].2 = None;
        }
    }
    for (slot, value_type) in pending_statics {
        if let Some(zero) = struct_field_zero(
            module,
            assembly,
            type_offset,
            type_index,
            own_fields,
            *value_type,
        ) {
            module.set_static_default(*slot, zero);
        }
    }
}

/// Binds each `newarr` element-type token to its elements' zero value, and -- for a sized
/// primitive element type -- the element type's [`PrimKind`], so `newarr` packs the array's
/// element storage at the true byte width (and `System.Buffer` can size its byte image; a
/// `byte[]` and an `int[]` are otherwise indistinguishable on the stack).
fn bind_array_defaults(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    type_index: &TypeNameIndex,
    enum_zeros: &BTreeMap<String, Value>,
    tokens: &BTreeSet<Token>,
) {
    for token in tokens {
        if let Some(default) = array_element_default(assembly, *token, enum_zeros) {
            module.bind_array_default(asm, *token, default);
        }
        if let Some(kind) = assembly
            .type_token_name(*token)
            .and_then(|name| array_prim_kind_of(name.namespace, name.name))
        {
            module.bind_array_prim_kind(asm, *token, kind);
        }
        if module.type_id_of(asm, *token).is_none() {
            if let Some(key) = type_index_key(assembly, *token) {
                if let Some(id) = type_index.get(&key).copied() {
                    module.bind_type_token(asm, *token, id);
                }
            }
        }
    }
}

/// Records, for each `box` operand type token naming `System.Boolean` or `System.Char`, the
/// [`BoxedPrimitive`] display kind -- so a boxed `bool`/`char` displays as `"True"`/`"False"` or
/// its character rather than the raw `Int32` the stack collapses both into. The kind comes from the
/// operand's metadata NAME ([`Assembly::type_token_name`]), which resolves even for a corlib
/// `TypeRef` the runtime never loads (the incremental REPL's case); no other boxed type is recorded
/// (a plain integer, enum, or struct box keeps its normal display path).
fn bind_box_primitives(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    tokens: &BTreeSet<Token>,
) {
    for token in tokens {
        if let Some(kind) = assembly
            .type_token_name(*token)
            .and_then(|name| box_primitive_kind(name.namespace, name.name))
        {
            module.bind_box_primitive(asm, *token, kind);
        }
    }
}

/// The [`BoxedPrimitive`] display kind of a boxed `System` primitive type name, or `None` for any
/// type whose boxed display already matches its underlying `Int32` (every other integer primitive)
/// or is handled elsewhere. Only `Boolean` and `Char` differ from the raw integer, so only they are
/// classified.
fn box_primitive_kind(namespace: &str, name: &str) -> Option<BoxedPrimitive> {
    if namespace != "System" {
        return None;
    }
    match name {
        "Boolean" => Some(BoxedPrimitive::Boolean),
        "Char" => Some(BoxedPrimitive::Char),
        _ => None,
    }
}

/// The [`PrimKind`] of a sized primitive element type -- the .NET "primitive of fixed size"
/// set (the integer types, `Char`, `Boolean`, `Single`, `Double`), which `newarr` packs and
/// `System.Buffer.BlockCopy` / `ByteLength` accept. `None` for anything else, including
/// `IntPtr`/`UIntPtr` (whose size is not fixed and which `System.Buffer` rejects), references,
/// and value types -- such an array keeps boxed element storage, and a `Buffer` call over it
/// raises `ArgumentException`. The kind's read canonicalization mirrors
/// `array_element_default`'s widening (a `Byte` element reads back as the zero-extended
/// `Int32` its stack value is).
fn array_prim_kind_of(namespace: &str, name: &str) -> Option<PrimKind> {
    if namespace != "System" {
        return None;
    }
    Some(match name {
        "Boolean" | "Byte" => PrimKind::U1,
        "SByte" => PrimKind::I1,
        "Int16" => PrimKind::I2,
        "UInt16" | "Char" => PrimKind::U2,
        "Int32" | "UInt32" => PrimKind::I4,
        "Single" => PrimKind::F4,
        "Int64" | "UInt64" => PrimKind::I8,
        "Double" => PrimKind::F8,
        _ => return None,
    })
}

/// Marks each `newobj` token whose constructor is declared by a value type, so the
/// interpreter builds a struct value in place rather than a heap instance.
///
/// A same-assembly `MethodDef` token names a value type defined here (its row is in
/// `value_type_method_rows`). A `MemberRef` newobj of a value type defined in ANOTHER loaded
/// assembly (e.g. a program's `new System.DateTime(...)` against the managed corlib) must be
/// marked too -- otherwise the rvalue `new Struct(...)` allocates a heap object and the struct
/// loses value semantics (a chained `new DateTime(..).AddMonths(8).Day` then reads the wrong
/// `this`). `bind_bcl_calls` has already bound such a `MemberRef` to the defining assembly's
/// ctor [`MethodId`], so resolving it here and asking whether that method declares a value type
/// covers the cross-assembly case. A delegate / reference-type `MemberRef` ctor declares no
/// value type, so it is left for the heap path.
fn mark_value_type_ctors(
    module: &mut Module,
    asm: u8,
    newobj_tokens: &BTreeSet<Token>,
    value_type_method_rows: &BTreeSet<u32>,
) {
    for token in newobj_tokens {
        let is_value_type_ctor = if token.table() == METHOD_DEF {
            value_type_method_rows.contains(&token.row())
        } else {
            module
                .resolve(asm, *token)
                .is_some_and(|ctor| module.method_declares_value_type(ctor))
        };
        if is_value_type_ctor {
            module.mark_value_type_ctor(asm, *token);
        }
    }
}

/// Marks a same-assembly (`MethodDef`) `newobj` of a `System.Collections` list `.ctor` declared in
/// this assembly, so a corlib-INTERNAL `new ArrayList()` allocates a native list at construction.
/// `bind_bcl_calls` already covers the cross-assembly (`MemberRef`) form for a program's `newobj`;
/// this is the same-assembly analog (modelled on [`mark_value_type_ctors`]). The per-row arity was
/// captured as the type's methods were walked. (StringBuilder is not marked here: it is fully
/// managed, and its ctor runs the managed body.)
fn mark_same_assembly_ctors(
    module: &mut Module,
    asm: u8,
    newobj_tokens: &BTreeSet<Token>,
    list_ctor_rows: &BTreeMap<u32, u16>,
) {
    for token in newobj_tokens {
        if token.table() != METHOD_DEF {
            continue;
        }
        if let Some(&params) = list_ctor_rows.get(&token.row()) {
            module.mark_list_ctor(asm, *token, params);
        }
    }
}

/// Binds each `ldtoken`'d field's RVA initializer bytes into the module, so
/// `RuntimeHelpers.InitializeArray` can fill a constant array literal from them.
fn bind_field_rva_data(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    field_tokens: &BTreeSet<Token>,
) {
    for token in field_tokens {
        if let Some(data) = assembly.field_rva_data(*token) {
            module.bind_field_rva(asm, *token, data);
        }
    }
}

/// Binds each cross-assembly static-field reference (an `ldsfld`/`stsfld`/`ldsflda` whose
/// operand is a `MemberRef` to a static field defined in another loaded assembly) to that
/// assembly's storage slot, resolved by qualified name through `field_index`.
///
/// The declaring type comes from the `MemberRef` parent (a `TypeRef`/`TypeDef`, named via
/// [`lamella_metadata::Assembly::type_token_full_name`]) and the field from the member name; the
/// pair keys `field_index` (which [`bind_static_field`] populated as the corlib loaded). The
/// program's token then shares the corlib's slot, so a `ldsfld
/// [corlib]System.BitConverter::IsLittleEndian` reads the cell the corlib `.cctor` set. A
/// const corlib field is inlined by csc (never `ldsfld`'d) and so is absent from the index;
/// an already-bound token (a same-assembly `MemberRef`, if one ever arises) is left alone.
/// Only a field `MemberRef` is considered -- a method one would not be a static-field operand.
fn bind_static_field_refs(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    field_index: &FieldNameIndex,
    tokens: &BTreeSet<Token>,
) {
    for token in tokens {
        if module.static_field_slot(asm, *token).is_some() {
            continue;
        }
        let Some(member) = assembly.member_ref(token.row()) else {
            continue;
        };
        if !member.is_field() {
            continue;
        }
        mark_field_through_closed_instantiation(assembly, module, asm, &member, *token);
        let (Some((declaring_namespace, declaring_name)), Some(field_name)) =
            (assembly.type_token_full_name(member.parent()), member.name())
        else {
            continue;
        };
        let key = field_key(&declaring_namespace, &declaring_name, field_name);
        if let Some(&slot) = field_index.statics.get(&key) {
            module.bind_static_field_ref(asm, *token, slot);
        }
    }
}

/// Marks a field `MemberRef` whose parent is a CLOSED generic instantiation as unlowered, as
/// [`bind_generic_calls`] and the `TypeSpec` arm of the member binder mark a call site, until the
/// monomorphizer binds it to the instantiation's own field and withdraws the mark.
///
/// An unbound field site was the one kind nothing marked, so `validate_profile`, which reads the mark,
/// let an image carrying one bake, and the device trapped `UnresolvedField` on a bare token at the first
/// read.
fn mark_field_through_closed_instantiation(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    member: &lamella_metadata::MemberRef<'_>,
    token: Token,
) {
    let parent = member.parent();
    if parent.table() != TYPE_SPEC {
        return;
    }
    let spec = assembly.type_spec_signature(parent);
    if matches!(spec, Some(lamella_metadata::SigType::GenericInst { .. }))
        && !spec.as_ref().is_some_and(monomorphize::mentions_parameter)
    {
        module.mark_unlowered_generic(asm, token);
    }
}

/// Binds a program's `ldfld`/`stfld`/`ldflda` `MemberRef` to another assembly's INSTANCE field, by
/// qualified name through `field_index`.
///
/// The instance twin of [`bind_static_field_refs`], and it exists for the same reason: the two
/// assemblies' tokens are unrelated, so only the name can match them. It went unwritten because
/// nothing needed it -- the corlib and the libraries above it expose behaviour through properties
/// and methods, and a `MemberRef` to a public FIELD in another assembly first appears with the
/// compatibility surfaces, whose parameter objects are declared as bare public fields and must stay
/// that way to be what an app was compiled against.
fn bind_instance_field_refs(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    field_index: &FieldNameIndex,
    type_index: &TypeNameIndex,
    tokens: &BTreeSet<Token>,
) {
    for token in tokens {
        if module.field_slot(asm, *token).is_some() {
            continue;
        }
        let Some(member) = assembly.member_ref(token.row()) else {
            continue;
        };
        if !member.is_field() {
            continue;
        }
        mark_field_through_closed_instantiation(assembly, module, asm, &member, *token);
        let (Some((declaring_namespace, declaring_name)), Some(field_name)) =
            (assembly.type_token_full_name(member.parent()), member.name())
        else {
            continue;
        };
        let key = field_key(&declaring_namespace, &declaring_name, field_name);
        if let Some(&slot) = field_index.instances.get(&key) {
            module.bind_field(asm, *token, slot);
            if let Some(&type_id) = type_index.get(&type_key(&declaring_namespace, &declaring_name)) {
                module.bind_field_type(asm, *token, type_id);
            }
        }
    }
}

/// Records the simple (unqualified) name of each `ldtoken`'d type, so
/// `System.Type.get_Name` can render it (`typeof(int).Name` -> "Int32"). The handle the
/// intrinsic receives is the asm-folded token, matching the module's name key.
fn bind_type_names(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    type_index: &TypeNameIndex,
    type_tokens: &BTreeSet<Token>,
) {
    for token in type_tokens {
        if let Some(name) = assembly.type_token_name(*token) {
            module.bind_type_name(asm, *token, name.name.into());
            if module.type_id_of(asm, *token).is_none() {
                if let Some(id) = type_index_key(assembly, *token).and_then(|key| type_index.get(&key).copied()) {
                    module.bind_type_token(asm, *token, id);
                }
            }
        }
    }
}

/// A TypeRef may already be bound to its definition. Otherwise its enclosing
/// types are part of the name to look up (ECMA-335 II.22.38).
fn referenced_type_handle(
    assembly: &Assembly,
    module: &Module,
    asm: u8,
    token: Token,
) -> Option<u64> {
    module
        .type_id_of(asm, token)
        .and_then(|id| module.type_handle_of(id))
        .or_else(|| module.type_handle_by_name(&assembly.type_full_name(token)?))
}

/// Resolves a field's or method-return `SigType` to the asm-folded handle of its `Type`, for
/// `FieldInfo.FieldType` / `MethodInfo.ReturnType`. Primitives / string / object / void resolve by
/// name through the type index (to the corlib type); a same-assembly class/struct uses its folded
/// `TypeDef` token; a cross-assembly `TypeRef` resolves by name. A vector's handle is its element type's with one
/// more dimension counted in it. `None` for a rectangular array, a pointer and a by-ref.
fn sigtype_to_type_handle(
    assembly: &Assembly,
    module: &Module,
    asm: u8,
    sig: &SigType,
    type_index: &TypeNameIndex,
) -> Option<u64> {
    let by_name = |namespace: &str, name: &str| {
        let key = if namespace.is_empty() {
            String::from(name)
        } else {
            alloc::format!("{namespace}.{name}")
        };
        module
            .type_handle_by_name(&key)
            .or_else(|| type_index.get(&key).and_then(|id| module.type_handle_of(*id)))
    };
    match sig {
        SigType::Boolean => by_name("System", "Boolean"),
        SigType::Char => by_name("System", "Char"),
        SigType::I1 => by_name("System", "SByte"),
        SigType::U1 => by_name("System", "Byte"),
        SigType::I2 => by_name("System", "Int16"),
        SigType::U2 => by_name("System", "UInt16"),
        SigType::I4 => by_name("System", "Int32"),
        SigType::U4 => by_name("System", "UInt32"),
        SigType::I8 => by_name("System", "Int64"),
        SigType::U8 => by_name("System", "UInt64"),
        SigType::R4 => by_name("System", "Single"),
        SigType::R8 => by_name("System", "Double"),
        SigType::IntPtr => by_name("System", "IntPtr"),
        SigType::UIntPtr => by_name("System", "UIntPtr"),
        SigType::String => by_name("System", "String"),
        SigType::Object => by_name("System", "Object"),
        SigType::Void => by_name("System", "Void"),
        SigType::Class(token) | SigType::ValueType(token) => {
            if token.0 >> 24 == u32::from(TYPE_DEF) {
                Some(asm_key(asm, token.0))
            } else {
                referenced_type_handle(assembly, module, asm, *token).or_else(|| {
                    let key = type_index_key(assembly, *token)?;
                    module.type_handle_of(*type_index.get(&key)?)
                })
            }
        }
        SigType::SzArray(element) => {
            sigtype_to_type_handle(assembly, module, asm, element, type_index).and_then(vector_type)
        }
        _ => None,
    }
}

/// The type in an array type of any number of vectors, and that number.
#[cfg(feature = "reflection")]
fn in_vectors(mut signature: &SigType) -> (&SigType, usize) {
    let mut vectors = 0;
    while let SigType::SzArray(element) = signature {
        signature = element;
        vectors += 1;
    }
    (signature, vectors)
}

/// Records what `System.Type` answers about the type `type_def` declares -- its namespace and full
/// name, whether it is an enum, a value type, an interface, abstract or public, and its base type's
/// handle -- under `type_handle`, the handle `typeof` yields for it. The runtime's type tests read the
/// same record, to tell a value type from a reference type and an interface from a class.
///
/// Both loaders record a type through this one function: the eager one for each type of each
/// assembly it loads, and the lazy one for each corlib type as it materializes it.
#[cfg(feature = "reflection")]
fn record_reflect_type(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    type_handle: u64,
    type_def: &TypeDef<'_>,
) {
    let Some(full_name) = assembly.type_full_name(type_def.token()) else {
        return;
    };
    // The outermost class supplies the namespace (ECMA-335 II.22.32).
    let outer = full_name.split_once('+').map_or(full_name.as_str(), |(outer, _)| outer);
    let namespace = outer.rsplit_once('.').map_or("", |(namespace, _)| namespace);
    let extends = type_def.extends();
    let has_base = extends.row() != 0;
    let is_enum = has_base
        && assembly
            .type_token_name(extends)
            .is_some_and(|base| base.namespace == "System" && base.name == "Enum");
    let base_handle = {
        if !has_base {
            0
        } else if extends.0 >> 24 == u32::from(TYPE_DEF) {
            asm_key(asm, extends.0)
        } else {
            referenced_type_handle(assembly, module, asm, extends).unwrap_or(0)
        }
    };
    let generic_definition = record_type_parameters(assembly, module, type_handle, type_def.token().row() << 1);
    module.bind_reflect_type(
        type_handle,
        ReflectType {
            namespace: String::from(namespace),
            full_name,
            is_enum,
            is_value_type: type_def.is_value_type() && !is_special_reference_base(type_def.name()),
            is_interface: type_def.is_interface(),
            is_abstract: type_def.is_abstract(),
            is_public: type_def.is_public(),
            base_handle,
            generic_definition,
            constructed_generic: false,
        },
    );
}

/// The type parameters of a type or method in their declared order.
#[cfg(feature = "reflection")]
fn record_type_parameters(assembly: &Assembly, module: &mut Module, handle: u64, owner: u32) -> bool {
    let own = || assembly.generic_params().filter(|&(_, _, declared_by, _)| declared_by == owner);
    let count = own().count();
    if count == 0 {
        return false;
    }
    let mut names = String::new();
    for position in 0..count {
        if position != 0 {
            names.push(',');
        }
        names.push_str(own().find(|&(index, ..)| index as usize == position).and_then(|(.., name)| name).unwrap_or(""));
    }
    module.bind_type_parameters(handle, names);
    true
}

/// A parameter of an open type or method appears by name in a signature.
#[cfg(feature = "reflection")]
fn open_arguments(module: &Module, handle: u64) -> Vec<lamella_generics::TypeArg> {
    module.type_parameters(handle).into_iter().flat_map(|names| names.split(','))
        .map(|name| lamella_generics::TypeArg::Named { name: name.into(), value_type: false })
        .collect()
}

/// What the text of a member has for a type, as .NET writes it: the simple name of a primitive or nested type, also in an
/// array and behind a pointer or a reference, and the full name of any other type. The runtime writes a type that has a
/// handle by the same rule.
#[cfg(feature = "reflection")]
fn signature_text(ty: &lamella_generics::TypeArg) -> String {
    use lamella_generics::TypeArg;
    use lamella_metadata::signature::element;
    let mut root = ty;
    while let TypeArg::Pointer(inner) | TypeArg::ByRef(inner) | TypeArg::SzArray(inner)
        | TypeArg::Array { element: inner, .. } = root
    {
        root = inner;
    }
    let (text, full) = (ty.name(), root.name());
    let simple = match root {
        TypeArg::Primitive(element::STRING | element::OBJECT) => None,
        TypeArg::Primitive(_) => full.strip_prefix("System."),
        TypeArg::Named { name, .. } | TypeArg::Instance { definition: name, .. } => name.rsplit_once('+').map(|(_, inner)| inner),
        _ => None,
    };
    match simple {
        Some(simple) => String::from(simple) + &text[full.len()..],
        None => text,
    }
}

/// The declaring assembly supplies a member's signature. The type used for
/// the lookup supplies the arguments that replace its type parameters.
#[cfg(feature = "reflection")]
struct MemberSignatures<'a, 'pe> {
    assembly: &'a Assembly<'pe>,
    arguments: &'a [lamella_generics::TypeArg],
    resolve: &'a mut dyn FnMut(&mut Module, &SigType) -> Option<u64>,
}

#[cfg(feature = "reflection")]
impl MemberSignatures<'_, '_> {
    /// Records a spelling only where there is no type handle to read it from.
    /// The subsequent pass over constructed types can still supply a handle.
    fn record(&mut self, module: &mut Module, member: u64, sequence: u16, signature: &SigType) -> Option<u64> {
        if let Some(handle) = (self.resolve)(module, signature) {
            return Some(handle);
        }
        let (element, _) = in_vectors(signature);
        if matches!(element, SigType::GenericInst { .. }) && !monomorphize::mentions_parameter(element) {
            module.note_unresolved_member_type(member);
        }
        let ty = lamella_generics::sig_to_type_arg(self.assembly, signature).ok()?;
        // A rectangular array or a pointer gets a handle as it does where an attribute names it.
        if let SigType::Array { element, .. } | SigType::Pointer(element) = element
            && ty.is_closed()
            && !matches!(in_vectors(element).0, SigType::GenericInst { .. })
            && let Some(handle) = attribute_types::resolve(&ty.name(), self.assembly, module, (member >> 32) as u8)
        {
            return Some(handle);
        }
        let ty = if ty.is_closed() {
            ty
        } else {
            ty.substitute(self.arguments, &open_arguments(module, member))?
        };
        module.bind_signature_type(member, sequence, signature_text(&ty));
        None
    }
}

/// Records what reflection reads of one field of the type `type_handle`: under `handle`, the token a
/// `FieldInfo` for it is, its name, its flags, a constant's value and its type. Answers its entry in the
/// type's field list ([`bind_reflect_fields`]), or nothing for a field without a name.
#[cfg(feature = "reflection")]
fn record_reflect_field(
    module: &mut Module,
    type_handle: u64,
    handle: u64,
    field: &lamella_metadata::Field<'_>,
    types: &mut MemberSignatures<'_, '_>,
) -> Option<ReflectField> {
    let name = field.name()?;
    module.bind_type_field_name(type_handle, name, handle);
    module.bind_type_name((handle >> 32) as u8, Token(handle as u32), String::from(name));
    let flags = field.flags();
    let is_literal = flags & 0x0040 != 0;
    let is_static = flags & 0x0010 != 0;
    module.bind_field_meta(handle, is_literal, is_static);
    if let Some(constant) = field.constant().filter(|_| is_literal) {
        module.bind_field_constant(handle, field_constant_of(constant));
    }
    if let Some(field_type) =
        field.signature().and_then(|signature| types.record(module, handle, 0, &signature))
    {
        module.bind_member_type(handle, field_type);
    }
    Some(ReflectField {
        handle,
        is_static,
        is_public: flags & 0x0007 == 0x0006,
        is_private: flags & 0x0007 == 0x0001,
        is_literal,
    })
}

/// Records the field list of the type `type_handle` in .NET's order: the instance fields, the static ones,
/// the constants, each as declared.
#[cfg(feature = "reflection")]
fn bind_reflect_fields(module: &mut Module, type_handle: u64, mut fields: Vec<ReflectField>) {
    fields.sort_by_key(|field| (field.is_static, field.is_literal));
    module.bind_type_fields(type_handle, fields);
}

/// Records what reflection reads of one method or constructor of the type `type_handle`, declared in
/// `assembly`, whose id is `asm`: under `handle`, the token a `MethodInfo` or a `ConstructorInfo` for it
/// is, its name, its flags, its parameters with their attributes, and what it returns. Answers its entry in
/// the type's method list; a constructor is listed apart, and a type initializer nowhere.
#[cfg(feature = "reflection")]
fn record_reflect_method(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    type_handle: u64,
    handle: u64,
    method: &Method<'_>,
    types: &mut MemberSignatures<'_, '_>,
) -> Option<ReflectMethod> {
    for param in method.params() {
        let target = param_attr_key(handle, param.sequence() as u16);
        record_target_attributes(assembly, module, asm, target, param.token());
    }
    let name = method.name()?;
    module.bind_type_method_name(type_handle, name, handle);
    module.bind_type_name((handle >> 32) as u8, Token(handle as u32), String::from(name));
    if name == ".cctor" {
        return None;
    }
    let flags = method.flags();
    let is_public = flags & 0x0007 == 0x0006;
    let signature = method.signature();
    let mut attributes = flags;
    if let Some(signature) = &signature {
        if signature.generic_param_count > 0 {
            attributes |= METHOD_IS_OPEN;
            record_type_parameters(assembly, module, handle, (method.token().row() << 1) | 1);
        }
        if signature.is_vararg {
            attributes |= METHOD_IS_VARARG;
        }
    }
    module.bind_method_attrs(handle, attributes);
    let mut names: Vec<String> = Vec::new();
    for param in method.params() {
        let sequence = param.sequence() as usize;
        if sequence >= 1 {
            if names.len() < sequence {
                names.resize(sequence, String::new());
            }
            names[sequence - 1] = String::from(param.name().unwrap_or(""));
        }
    }
    let parameters: Vec<MethodParam> = parameters_of(signature.as_ref())
        .iter()
        .enumerate()
        .map(|(index, parameter)| MethodParam {
            type_handle: types.record(module, handle, (index + 1) as u16, parameter).unwrap_or(0),
            name: names.get(index).cloned().unwrap_or_default(),
        })
        .collect();
    let count = parameters.len();
    if signature.is_some() {
        module.bind_method_params(handle, parameters);
    }
    if name == ".ctor" {
        module.bind_type_ctor_overload(type_handle, handle, count);
        if count == 0 && is_public {
            if let Some(ctor) = module.resolve_by_handle(handle) {
                module.bind_type_ctor(type_handle, ctor);
            }
        }
        return None;
    }
    if let Some(signature) = signature.as_ref() {
        if flags & 0x0400 != 0 && Token(handle as u32).table() == METHOD_DEF {
            let key = sig_encode(assembly, name, &signature.parameters, signature.generic_param_count, &[]);
            module.bind_abstract_method_sig(handle, &key);
        }
        if let Some(returned) = types.record(module, handle, 0, &signature.return_type) {
            module.bind_member_type(handle, returned);
        }
    }
    Some(ReflectMethod { handle, is_static: flags & 0x0010 != 0, is_public })
}

/// The file name that the manifest module reports.
#[cfg(feature = "reflection")]
fn record_module_name(module: &mut Module, asm: u8, assembly: &Assembly) {
    if let Some(name) = assembly.module_name() {
        module.bind_type_name(asm, Token::new(lamella_metadata::tables::table::MODULE, 1), String::from(name));
    }
}

/// What `Assembly.FullName` answers for `assembly`.
fn assembly_display_name(assembly: &Assembly) -> String {
    let simple = assembly.assembly_name().unwrap_or("");
    alloc::format!("{simple}, Version=0.0.0.0, Culture=neutral, PublicKeyToken=null")
}

/// Records, for every target in this assembly, the custom attributes applied to it (decoded
/// and resolved to a runtime form) and the member-name maps `Type.GetField`/`GetMethod`/
/// `GetProperty` resolve through. For a type and each of its fields, methods, and properties,
/// each applied attribute whose constructor is an instantiable same-module method becomes a
/// [`LoadedAttribute`] keyed by the target's asm-folded token (the `Type` / `MemberInfo` handle a
/// `GetCustomAttributes` receiver carries). Framework/compiler attributes (whose ctor is a
/// cross-assembly `MemberRef` that resolves to no `MethodId`) are skipped. The member-name maps
/// let an accessor map a name to the member handle whose attributes then read here.
fn record_custom_attributes(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    #[cfg_attr(not(feature = "NETMFv4_4"), allow(unused_variables))] type_index: &TypeNameIndex,
) {
    #[cfg(feature = "reflection")]
    {
        use lamella_metadata::tables::table::{ASSEMBLY, MODULE};
        record_module_name(module, asm, assembly);
        for row in [Token::new(ASSEMBLY, 1), Token::new(MODULE, 1)] {
            record_target_attributes(assembly, module, asm, asm_key(asm, row.0), row);
        }
    }
    for (local_index, type_def) in assembly.type_defs().enumerate() {
        let type_token = Token::new(TYPE_DEF, (local_index + 1) as u32);
        let type_handle = asm_key(asm, type_token.0);
        record_target_attributes(assembly, module, asm, type_handle, type_token);
        #[cfg(feature = "reflection")]
        if let Some(type_name) = type_def.name() {
            module.bind_type_name(asm, type_token, String::from(type_name.name));
            record_reflect_type(assembly, module, asm, type_handle, &type_def);
        }
        let every = (MemberLookups::NONE, MemberLookups::ALL);
        record_type_members(assembly, module, asm, type_handle, &type_def, type_index, every);
        for method in type_def.methods() {
            let handle = asm_key(asm, method.token().0);
            if is_wall_clock_setter(&type_def, &method) {
                if let Some(setter) = module.resolve_by_handle(handle) {
                    module.bind_wall_clock_setter(setter);
                }
            }
            if is_wall_clock_source(&type_def, &method) {
                if let Some(reader) = module.resolve_by_handle(handle) {
                    module.bind_wall_clock_source(reader);
                }
            }
            if is_pin_event_dispatch(&type_def, &method) {
                if let Some(dispatch) = module.resolve_by_handle(handle) {
                    module.bind_pin_event_dispatch(dispatch);
                }
            }
            if is_pin_event_lost(&type_def, &method) {
                if let Some(report) = module.resolve_by_handle(handle) {
                    module.bind_pin_event_lost(report);
                }
            }
        }
    }
}

/// Records the members that `type_def` declares, a type of `assembly` whose handle is `type_handle`: the custom
/// attributes applied to each field, method, property and event and, where the build has reflection, what it reads of
/// the member. Those alone that `lookups.1` find, and not those that `lookups.0` find, which were recorded before.
fn record_type_members(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    #[cfg_attr(not(feature = "reflection"), allow(unused_variables))] type_handle: u64,
    type_def: &TypeDef<'_>,
    #[cfg_attr(not(feature = "reflection"), allow(unused_variables))] type_index: &TypeNameIndex,
    lookups: (MemberLookups, MemberLookups),
) {
    let (before, now) = lookups;
    #[cfg(feature = "reflection")]
    let mut types = MemberSignatures {
        assembly,
        arguments: &open_arguments(module, type_handle),
        resolve: &mut |module, sig| sigtype_to_type_handle(assembly, module, asm, sig, type_index),
    };
    let wanted = |kind: MemberLookups| now.any_of(kind) && !before.any_of(kind);
    #[cfg(feature = "reflection")]
    let mut reflect_fields = Vec::new();
    for field in type_def.fields().filter(|_| wanted(MemberLookups::FIELDS)) {
        let handle = asm_key(asm, field.token().0);
        record_target_attributes(assembly, module, asm, handle, field.token());
        #[cfg(feature = "reflection")]
        reflect_fields.extend(record_reflect_field(module, type_handle, handle, &field, &mut types));
    }
    #[cfg(feature = "reflection")]
    if wanted(MemberLookups::FIELDS) {
        bind_reflect_fields(module, type_handle, reflect_fields);
    }
    #[cfg(feature = "reflection")]
    let mut reflect_methods = if before.is_none() { Vec::new() } else { module.type_methods(type_handle) };
    for method in type_def.methods() {
        if !wanted(MemberLookups::of_method(method.name().unwrap_or(""))) {
            continue;
        }
        let handle = asm_key(asm, method.token().0);
        record_target_attributes(assembly, module, asm, handle, method.token());
        #[cfg(feature = "reflection")]
        reflect_methods.extend(record_reflect_method(
            assembly,
            module,
            asm,
            type_handle,
            handle,
            &method,
            &mut types,
        ));
    }
    #[cfg(feature = "reflection")]
    {
        // In the order they are declared in, whichever lookup brought each of them in.
        reflect_methods.sort_by_key(|method| method.handle);
        module.bind_type_methods(type_handle, reflect_methods);
    }
    for property in type_def.properties().filter(|_| wanted(MemberLookups::ROWS)) {
        let handle = asm_key(asm, property.token().0);
        record_target_attributes(assembly, module, asm, handle, property.token());
        #[cfg(feature = "reflection")]
        if let Some(name) = property.name() {
            module.bind_type_property_name(type_handle, name, handle);
        }
    }
    for event in type_def.events().filter(|_| wanted(MemberLookups::ROWS)) {
        let handle = asm_key(asm, event.token().0);
        record_target_attributes(assembly, module, asm, handle, event.token());
        #[cfg(feature = "reflection")]
        if let Some(name) = event.name() {
            module.bind_type_event_name(type_handle, name, handle);
        }
    }
}

/// Decodes and records the custom attributes applied to one target (`target_token`), keyed by
/// its asm-folded `target_handle`. Each attribute's value blob is decoded against its
/// constructor's parameter signature; an attribute whose ctor does not resolve to a same-module
/// [`MethodId`] (a framework attribute) is skipped, as is one whose attribute type has no declared
/// `TypeId` (so it cannot be instantiated).
fn record_target_attributes(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    target_handle: u64,
    target_token: Token,
) {
    for attribute in assembly.custom_attributes(target_token) {
        let ctor_token = attribute.constructor;
        let bound = module.resolve(asm, ctor_token).and_then(|ctor| Some((ctor, module.method_type(ctor)?)));
        // The image of a board has the class library's attribute classes only where the program uses them, so an
        // `[AttributeUsage]` is known by its name in the program there.
        let says_usage = match bound {
            Some((_, class)) => module.type_full_name(class) == Some("System.AttributeUsageAttribute"),
            None => assembly.resolve_method(ctor_token).and_then(|method| method.declaring_type)
                .is_some_and(|class| (class.namespace, class.name) == ("System", "AttributeUsageAttribute")),
        };
        if says_usage && let Some((inherited, allow_multiple)) = attribute_usage(attribute.value) {
            module.bind_attribute_usage(target_handle, inherited, allow_multiple);
        }
        let Some((ctor, type_id)) = bound else {
            continue;
        };
        let declared: Vec<SigType> = assembly
            .resolve_method(ctor_token)
            .and_then(|method| method.signature)
            .map(|signature| signature.parameters)
            .unwrap_or_default();
        let ctor_params: Vec<SigType> = declared
            .iter()
            .cloned()
            .map(|parameter| enum_parameter_at_width(module, asm, parameter))
            .collect();
        let Some(decoded) = decode_custom_attribute(attribute.value, &ctor_params, &|enum_name| {
            let handle = attr_type_handle(enum_name, assembly, module, asm);
            enum_underlying_element_type(handle.and_then(|h| module.enum_underlying_prim_by_handle(h)))
        }) else {
            continue;
        };
        let positional = decoded
            .fixed
            .iter()
            .zip(declared.iter().zip(&ctor_params))
            .map(|(argument, (declared, written))| {
                at_declared_width(positional_attr_value(argument, declared, assembly, module, asm), written)
            })
            .collect();
        let mut named = Vec::new();
        for argument in &decoded.named {
            let member = if argument.is_field {
                attribute_field_slot(assembly, module, asm, type_id, argument.name).map(NamedMember::Field)
            } else {
                attribute_setter_method(assembly, module, asm, type_id, argument.name).map(NamedMember::Property)
            };
            if let Some(member) = member {
                let value = attr_arg_to_value(&argument.value, assembly, module, asm);
                named.push((member, at_declared_width(value, &argument.ty)));
            }
        }
        module.add_custom_attribute(
            target_handle,
            LoadedAttribute {
                ctor,
                type_id,
                positional,
                named,
            },
        );
    }
}

/// The instance-field slot of the field named `name` that a named argument of an attribute of
/// class `type_id` assigns: its position among the class's instance fields, the slot a `stfld` /
/// `set_instance_field` addresses. The field is the class's own or a base class's (ECMA-334 2nd ed
/// 24.2: a named parameter is a non-static public field or property of the attribute class), declared
/// in this assembly -- read from its `TypeDef`s -- or in one loaded before it, read from the names the
/// module recorded for it. `None` if no class in the chain declares such an instance field.
fn attribute_field_slot(
    assembly: &Assembly,
    module: &Module,
    asm: u8,
    type_id: TypeId,
    name: &str,
) -> Option<u32> {
    let mut walk = Some(type_id);
    for _ in 0..=module.type_count() {
        let Some(class) = walk else { break };
        for type_def in assembly.type_defs() {
            if module.type_id_of(asm, type_def.token()) != Some(class) {
                continue;
            }
            for field in type_def.fields() {
                if !field.is_static() && field.name() == Some(name) {
                    return module.field_slot(asm, field.token());
                }
            }
        }
        #[cfg(feature = "reflection")]
        if let Some(field) = module.type_handle_of(class).and_then(|handle| module.type_field_handle(handle, name)) {
            if module.field_meta(field).is_some_and(|(_, is_static)| !is_static) {
                return module.field_slot((field >> 32) as u8, Token(field as u32));
            }
        }
        walk = module.type_base(class);
    }
    None
}

/// The bound [`MethodId`] of the property setter `set_<name>` (ECMA-335 6th ed I.10.4) a
/// named-PROPERTY argument of an attribute of class `type_id` invokes (ECMA-334 2nd ed 24.3.2: a
/// named argument naming a property sets that property). Invoking the setter (rather than guessing
/// a backing field)
/// handles auto- AND explicit-property setters alike. Found as [`attribute_field_slot`] finds a field:
/// on the class or a base class, in this assembly or in one loaded before it. `None` if no class in
/// the chain declares such a setter.
fn attribute_setter_method(
    assembly: &Assembly,
    module: &Module,
    asm: u8,
    type_id: TypeId,
    name: &str,
) -> Option<MethodId> {
    let setter = alloc::format!("set_{name}");
    let mut walk = Some(type_id);
    for _ in 0..=module.type_count() {
        let Some(class) = walk else { break };
        for type_def in assembly.type_defs() {
            if module.type_id_of(asm, type_def.token()) != Some(class) {
                continue;
            }
            for method in type_def.methods() {
                if method.name() == Some(setter.as_str()) {
                    return module.resolve(asm, Token::new(METHOD_DEF, method.rid()));
                }
            }
        }
        #[cfg(feature = "reflection")]
        if let Some(method) = module.type_handle_of(class).and_then(|handle| module.type_method_handle(handle, &setter)) {
            return module.resolve((method >> 32) as u8, Token(method as u32));
        }
        walk = module.type_base(class);
    }
    None
}

/// An attribute constructor's parameter as its custom attribute's blob writes the argument: an enum,
/// or an array of one, at the enum's underlying integer type, which the module records for an enum any
/// loaded assembly declares (ECMA-335 6th ed II.23.3); any other parameter as it is.
fn enum_parameter_at_width(module: &Module, asm: u8, parameter: SigType) -> SigType {
    match parameter {
        SigType::ValueType(token) => match module.enum_underlying_prim_by_handle(asm_key(asm, token.0)) {
            Some(CastPrim::I1) => SigType::I1,
            Some(CastPrim::U1) => SigType::U1,
            Some(CastPrim::I2) => SigType::I2,
            Some(CastPrim::U2) => SigType::U2,
            Some(CastPrim::U4) => SigType::U4,
            Some(CastPrim::I8) => SigType::I8,
            Some(CastPrim::U8) => SigType::U8,
            Some(_) => SigType::I4,
            None => SigType::ValueType(token),
        },
        SigType::SzArray(element) => SigType::SzArray(Box::new(enum_parameter_at_width(module, asm, *element))),
        other => other,
    }
}

/// A named enum argument is encoded at the width of the enum's field.
/// The element type bytes are defined by ECMA-335 II.23.1.16 and II.23.3.
fn enum_underlying_element_type(primitive: Option<CastPrim>) -> u8 {
    match primitive {
        Some(CastPrim::I1) => 0x04,
        Some(CastPrim::U1) => 0x05,
        Some(CastPrim::I2) => 0x06,
        Some(CastPrim::U2) => 0x07,
        Some(CastPrim::U4) => 0x09,
        Some(CastPrim::I8) => 0x0A,
        Some(CastPrim::U8) => 0x0B,
        _ => 0x08, // Int32
    }
}

/// Maps a decoded Constant-row value (II.22.9) to the KIND-preserving [`FieldConstant`] the
/// module stores for `FieldInfo.GetRawConstantValue`: bool/char keep their identity (they must
/// box as Boolean/Char, not bare ints), integers ride sign-extended with a wide flag, floats
/// per width (dropped to null on a no-float build -- no corpus does this), strings as UTF-16.
#[cfg(feature = "reflection")]
fn field_constant_of(constant: ConstantValue) -> lamella_cil_runtime::module::FieldConstant {
    use lamella_cil_runtime::module::FieldConstant;
    match constant {
        ConstantValue::Bool(value) => FieldConstant::Bool(value),
        ConstantValue::Char(value) => FieldConstant::Char(value),
        ConstantValue::I1(value) => FieldConstant::Int { value: i64::from(value), wide: false },
        ConstantValue::U1(value) => FieldConstant::Int { value: i64::from(value), wide: false },
        ConstantValue::I2(value) => FieldConstant::Int { value: i64::from(value), wide: false },
        ConstantValue::U2(value) => FieldConstant::Int { value: i64::from(value), wide: false },
        ConstantValue::I4(value) => FieldConstant::Int { value: i64::from(value), wide: false },
        ConstantValue::U4(value) => FieldConstant::Int { value: i64::from(value), wide: false },
        ConstantValue::I8(value) => FieldConstant::Int { value, wide: true },
        ConstantValue::U8(value) => FieldConstant::Int { value: value as i64, wide: true },
        #[cfg(feature = "float")]
        ConstantValue::R4(value) => FieldConstant::R4(value),
        #[cfg(feature = "float")]
        ConstantValue::R8(value) => FieldConstant::R8(value),
        #[cfg(not(feature = "float"))]
        ConstantValue::R4(_) | ConstantValue::R8(_) => FieldConstant::Null,
        ConstantValue::String(units) => FieldConstant::Str(units.into_boxed_slice()),
        ConstantValue::Null => FieldConstant::Null,
    }
}

/// What the blob of an `[AttributeUsage]` says: whether the class's attributes are inherited, and whether a target may
/// have several (ECMA-334 2nd ed 24.1.1). Its one positional argument is an enumeration of `int`.
fn attribute_usage(blob: &[u8]) -> Option<(bool, bool)> {
    let named = decode_custom_attribute(blob, &[SigType::I4], &|_| enum_underlying_element_type(None))?.named;
    let says = |name, unsaid| {
        named.iter().find(|argument| argument.name == name).map_or(unsaid, |argument| argument.value == AttrArg::Bool(true))
    };
    Some((says("Inherited", true), says("AllowMultiple", false)))
}

/// A whole number at the width of the parameter, field or property that takes it: a `long` stays one where its value
/// would fit in 32 bits.
fn at_declared_width(mut value: AttrValue, declared: &SigType) -> AttrValue {
    if let AttrValue::Int { wide, .. } = &mut value {
        *wide = matches!(declared, SigType::I8 | SigType::U8);
    }
    value
}

/// Records the argument and its type for the interpreter to use when it creates the attribute.
fn attr_arg_to_value(argument: &AttrArg, assembly: &Assembly, module: &mut Module, asm: u8) -> AttrValue {
    match argument {
        AttrArg::Bool(value) => AttrValue::Int {
            value: i64::from(*value),
            wide: false,
        },
        AttrArg::Char(value) => AttrValue::Int {
            value: i64::from(*value),
            wide: false,
        },
        AttrArg::Int(value) => AttrValue::Int {
            value: *value,
            wide: !(i32::MIN as i64..=i32::MAX as i64).contains(value),
        },
        AttrArg::UInt(value) => AttrValue::Int {
            value: *value as i64,
            wide: *value > u32::MAX as u64,
        },
        AttrArg::R4(value) => AttrValue::R4(*value),
        AttrArg::R8(value) => AttrValue::R8(*value),
        AttrArg::Str(text) => AttrValue::Str(text.encode_utf16().collect()),
        AttrArg::Units(bytes) => AttrValue::string_of(bytes),
        AttrArg::Null => AttrValue::Null,
        AttrArg::Type(name) => {
            #[cfg(feature = "reflection")]
            let handle = attribute_types::resolve(name, assembly, module, asm);
            #[cfg(not(feature = "reflection"))]
            let handle = attr_type_handle(name, assembly, module, asm);
            handle.map_or(AttrValue::Null, AttrValue::Type)
        }
        AttrArg::Boxed(ty, inner) => {
            let element = attr_element(ty, assembly, module, asm);
            let mut value = attr_arg_to_value(inner, assembly, module, asm);
            if let AttrValue::Int { wide, .. } = &mut value {
                let primitive = match element {
                    CastElem::Named(handle) => module.enum_underlying_prim_by_handle(handle),
                    CastElem::Prim(prim) => Some(prim),
                    _ => None,
                };
                *wide = matches!(primitive, Some(CastPrim::I8 | CastPrim::U8));
            }
            AttrValue::Boxed(element, Box::new(value))
        }
        AttrArg::Array(element, elements) => AttrValue::Array {
            element: attr_element(element, assembly, module, asm),
            elements: elements
                .iter()
                .map(|element| attr_arg_to_value(element, assembly, module, asm))
                .collect(),
        },
    }
}

/// A positional argument's value, as [`attr_arg_to_value`] makes it, except that an array of an
/// enum is created at the enum the constructor's signature names: the decoder read it at the
/// enum's underlying width ([`enum_parameter_at_width`]), which is all it was told (ECMA-335 6th ed
/// II.23.3: a fixed argument's type is the constructor's parameter's, which the blob does not repeat,
/// and an enum is stored as the value of its underlying integer type).
fn positional_attr_value(
    argument: &AttrArg,
    declared: &SigType,
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
) -> AttrValue {
    let mut value = attr_arg_to_value(argument, assembly, module, asm);
    if let (AttrValue::Array { element, .. }, SigType::SzArray(declared)) = (&mut value, declared) {
        if let SigType::ValueType(token) = declared.as_ref() {
            *element = CastElem::Named(asm_key(asm, token.0));
        }
    }
    value
}

/// The handle of the type a custom attribute's blob names by its serialized name (a `typeof`
/// argument's, or an enum's): the applying assembly's definition of it, else any loaded assembly's
/// (ECMA-335 6th ed II.23.3: a System.Type argument is stored as its canonical name, and one that
/// omits the assembly is looked for first in the current assembly, then in the system library).
fn attr_type_handle(name: &str, assembly: &Assembly, module: &Module, asm: u8) -> Option<u64> {
    let (full, scope) = serialized_type_parts(name)?;
    attr_definition_handle(full, scope, assembly, module, asm)
}

fn attr_definition<'a>(assembly: &Assembly<'a>, full: &str) -> Option<TypeDef<'a>> {
    let simple = full.rsplit(['.', '+']).next()?;
    assembly.type_defs().find(|def| {
        def.name().is_some_and(|name| name.name == simple)
            && assembly.type_full_name(def.token()).as_deref() == Some(full)
    })
}

fn attr_definition_handle(
    full: &str,
    scope: Option<&str>,
    assembly: &Assembly,
    module: &Module,
    asm: u8,
) -> Option<u64> {
    let scope = scope.and_then(|name| name.split(',').next()).map(str::trim);
    let owner = scope.and_then(|scope| {
        module.assembly_ids().into_iter().find(|&id| {
            module.assembly_name(id).and_then(|display| display.split(',').next()) == Some(scope)
        })
    });
    // A local definition can follow the attribute in the table and have no reflection record yet.
    if owner.is_none_or(|id| id == asm) && let Some(definition) = attr_definition(assembly, full) {
        return Some(asm_key(asm, definition.token().0));
    }
    module
        .type_handle_by_name(full)
        .filter(|&handle| owner.is_none_or(|id| id == (handle >> 32) as u8))
        .or_else(|| {
            module.assembly_types(owner?).into_iter().find(|&handle| {
                module.reflect_type(handle).is_some_and(|info| info.full_name == full)
            })
        })
}

/// The runtime type of an array element or a boxed argument. A serialized enum or
/// `System.Type` has no token, so the loader resolves it by name.
fn attr_element(element: &AttrElement, assembly: &Assembly, module: &Module, asm: u8) -> CastElem {
    match element {
        AttrElement::Sig(SigType::Class(Token(0))) => {
            module.type_handle_by_name("System.Type").map_or(CastElem::Lenient, CastElem::Named)
        }
        AttrElement::Sig(sig) => cast_elem_of_sig(asm, sig),
        AttrElement::Enum(name) => {
            attr_type_handle(name, assembly, module, asm).map_or(CastElem::Lenient, CastElem::Named)
        }
    }
}

/// The first comma outside brackets separates a type from its assembly or the next argument.
fn serialized_type_parts(serialized: &str) -> Option<(&str, Option<&str>)> {
    let mut depth = 0usize;
    let mut escaped = false;
    for (at, character) in serialized.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '[' => depth += 1,
            ']' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => {
                return Some((serialized[..at].trim(), Some(serialized[at + 1..].trim())));
            }
            _ => {}
        }
    }
    (depth == 0 && !escaped).then_some((serialized.trim(), None))
}
fn classify_type_test_tokens(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    type_index: &TypeNameIndex,
    tokens: &BTreeSet<Token>,
) {
    for token in tokens {
        if let Some(name) = assembly.type_token_name(*token) {
            if name.namespace == "System" {
                match name.name {
                    "Object" => module.mark_object_type_token(asm, *token),
                    "String" => module.mark_string_type_token(asm, *token),
                    _ => {}
                }
            }
            if module.type_id_of(asm, *token).is_none() {
                if let Some(id) = type_index_key(assembly, *token).and_then(|key| type_index.get(&key).copied()) {
                    module.bind_type_token(asm, *token, id);
                }
            }
            module.bind_cast_elem(
                asm,
                *token,
                cast_elem_of_name(asm, name.namespace, name.name, *token),
            );
            if is_array_base_name(name.namespace, name.name)
                && is_core_type_operand(assembly, module, asm, *token)
            {
                module.mark_array_base_name(asm, *token);
            }
        } else if let Some(sig) = assembly.type_spec_signature(*token) {
            module.bind_cast_elem(asm, *token, cast_elem_of_sig(asm, &sig));
            bind_signature_elements(assembly, module, asm, type_index, &sig);
        }
    }
}

/// Binds every named type a type test's signature carries, at any depth of arrays, pointers and a generic
/// instantiation's arguments, to its type in `type_index`, where the module has none bound yet. A type no
/// loaded assembly defines stays unbound. Array-base names use the same ownership rules as direct
/// operands, including core-library references whose definitions are unavailable.
fn bind_signature_elements(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    type_index: &TypeNameIndex,
    sig: &SigType,
) {
    match sig {
        SigType::SzArray(element) | SigType::Array { element, .. } | SigType::Pointer(element) => {
            bind_signature_elements(assembly, module, asm, type_index, element);
        }
        SigType::Class(token) | SigType::ValueType(token) => {
            if module.type_id_of(asm, *token).is_none() {
                if let Some(id) = type_index_key(assembly, *token).and_then(|key| type_index.get(&key).copied()) {
                    module.bind_type_token(asm, *token, id);
                }
            }
            if let Some(name) = assembly.type_token_name(*token) {
                module.bind_cast_elem(asm, *token, cast_elem_of_name(asm, name.namespace, name.name, *token));
                if is_array_base_name(name.namespace, name.name)
                    && is_core_type_operand(assembly, module, asm, *token)
                {
                    module.mark_array_base_name(asm, *token);
                }
            }
        }
        SigType::GenericInst { arguments, .. } => {
            for argument in arguments {
                bind_signature_elements(assembly, module, asm, type_index, argument);
            }
        }
        _ => {}
    }
}

/// Whether an array-base operand belongs to the core library. Definitions share the CLI's root
/// `System.Object` (II.22.37); resolved references use their defining handle's mark. A reference
/// that resolves to nothing belongs to the core library when its scope is an assembly the
/// referencing assembly takes `System.Object` from, which is a library it was compiled against as
/// its core whatever that library is named, or when its scope is the core library or one of its
/// standard facades by name.
fn is_core_type_operand(assembly: &Assembly, module: &Module, asm: u8, token: Token) -> bool {
    if token.table() == TYPE_DEF {
        return assembly.find_type("System", "Object")
            .is_some_and(|object| object.extends().row() == 0);
    }
    if token.table() != TYPE_REF {
        return false;
    }
    if let Some(handle) = module.type_id_of(asm, token).and_then(|id| module.type_handle_of(id)) {
        return module.cast_names_array_base(handle);
    }
    let Some(reference) = assembly.type_ref(token.row()) else { return false; };
    let Some(scope) = assembly_ref_name(assembly, reference.resolution_scope()) else {
        return false;
    };
    takes_object_from(assembly, scope)
        || matches!(
            scope,
            "mscorlib" | "System.Private.CoreLib" | "System.Runtime" | "netstandard"
        )
}

/// The name of the assembly `scope` refers to, when it is an `AssemblyRef` (II.22.5).
fn assembly_ref_name<'a>(assembly: &Assembly<'a>, scope: Token) -> Option<&'a str> {
    if scope.table() != ASSEMBLY_REF {
        return None;
    }
    assembly
        .assembly_ref(scope.row())
        .and_then(|reference| reference.name())
}

/// Whether an assembly takes `System.Object` from the assembly named `scope`, which makes that a
/// library it was compiled against as its core (II.22.38).
fn takes_object_from(assembly: &Assembly, scope: &str) -> bool {
    assembly.type_refs().any(|reference| {
        reference
            .name()
            .is_some_and(|name| name.namespace == "System" && name.name == "Object")
            && assembly_ref_name(assembly, reference.resolution_scope()) == Some(scope)
    })
}

/// The six interfaces every array implements, by namespace and name.
const ARRAY_INTERFACES: [TypeName<'static>; 6] = [
    TypeName { namespace: "System", name: "ICloneable" },
    TypeName { namespace: "System.Collections", name: "IList" },
    TypeName { namespace: "System.Collections", name: "ICollection" },
    TypeName { namespace: "System.Collections", name: "IEnumerable" },
    TypeName { namespace: "System.Collections", name: "IStructuralComparable" },
    TypeName { namespace: "System.Collections", name: "IStructuralEquatable" },
];

/// Whether `namespace.name` is `System.Array` or one of [`ARRAY_INTERFACES`]. Ownership is
/// checked separately: a same-named type in an application is a different type (I.8.5.2).
fn is_array_base_name(namespace: &str, name: &str) -> bool {
    (namespace, name) == ("System", "Array") || ARRAY_INTERFACES.contains(&TypeName { namespace, name })
}

/// The [`CastElem`] shape a NAMED cast-test token denotes: the exact `System` primitive /
/// `String` / `Object` by metadata name, else the named type itself (by asm-folded handle).
fn cast_elem_of_name(asm: u8, namespace: &str, name: &str, token: Token) -> CastElem {
    if namespace == "System" {
        let prim = match name {
            "Boolean" => Some(CastPrim::Bool),
            "Char" => Some(CastPrim::Char),
            "SByte" => Some(CastPrim::I1),
            "Byte" => Some(CastPrim::U1),
            "Int16" => Some(CastPrim::I2),
            "UInt16" => Some(CastPrim::U2),
            "Int32" => Some(CastPrim::I4),
            "UInt32" => Some(CastPrim::U4),
            "Int64" => Some(CastPrim::I8),
            "UInt64" => Some(CastPrim::U8),
            "Single" => Some(CastPrim::F4),
            "Double" => Some(CastPrim::F8),
            "IntPtr" => Some(CastPrim::I),
            "UIntPtr" => Some(CastPrim::U),
            _ => None,
        };
        if let Some(prim) = prim {
            return CastElem::Prim(prim);
        }
        match name {
            "String" => return CastElem::String,
            "Object" => return CastElem::Object,
            "Void" => return CastElem::Void,
            _ => {}
        }
    }
    CastElem::Named(asm_key(asm, token.0))
}

/// The [`CastElem`] shape a `TypeSpec` signature denotes. Tokens inside the signature are in
/// the same assembly's token space as the spec row itself. A generic instantiation of a value type
/// becomes [`CastElem::GenericValueType`]; shapes the cast checks do not model (byrefs,
/// a generic instantiation of a class or an interface) become
/// [`CastElem::Lenient`].
fn cast_elem_of_sig(asm: u8, sig: &SigType) -> CastElem {
    match sig {
        SigType::Boolean => CastElem::Prim(CastPrim::Bool),
        SigType::Char => CastElem::Prim(CastPrim::Char),
        SigType::I1 => CastElem::Prim(CastPrim::I1),
        SigType::U1 => CastElem::Prim(CastPrim::U1),
        SigType::I2 => CastElem::Prim(CastPrim::I2),
        SigType::U2 => CastElem::Prim(CastPrim::U2),
        SigType::I4 => CastElem::Prim(CastPrim::I4),
        SigType::U4 => CastElem::Prim(CastPrim::U4),
        SigType::I8 => CastElem::Prim(CastPrim::I8),
        SigType::U8 => CastElem::Prim(CastPrim::U8),
        SigType::R4 => CastElem::Prim(CastPrim::F4),
        SigType::R8 => CastElem::Prim(CastPrim::F8),
        SigType::IntPtr => CastElem::Prim(CastPrim::I),
        SigType::UIntPtr => CastElem::Prim(CastPrim::U),
        SigType::String => CastElem::String,
        SigType::Object => CastElem::Object,
        SigType::Void => CastElem::Void,
        SigType::Class(token) | SigType::ValueType(token) => {
            CastElem::Named(asm_key(asm, token.0))
        }
        SigType::SzArray(element) => CastElem::Array(Box::new(cast_elem_of_sig(asm, element))),
        SigType::Pointer(element) => CastElem::Pointer(Box::new(cast_elem_of_sig(asm, element))),
        SigType::Array { element, rank } => CastElem::MdArray {
            element: Box::new(cast_elem_of_sig(asm, element)),
            rank: *rank,
        },
        SigType::GenericInst { definition, .. } if matches!(definition.as_ref(), SigType::ValueType(_)) => {
            CastElem::GenericValueType
        }
        _ => CastElem::Lenient,
    }
}

/// The data layout of the tier about to execute, in which `sizeof` and a field's byte offset are
/// measured.
fn executing_target_layout() -> TargetLayout {
    if lamella_cil_runtime::native_pointer_size() >= 8 {
        TargetLayout::lp64()
    } else {
        TargetLayout::ilp32()
    }
}

/// What became of one type's field-offset record ([`record_field_offsets`]).
enum OffsetRecord {
    /// Recorded, or never to be: nothing changes for this type on another pass.
    Settled,
    /// A type it builds on -- its base, or a struct one of its fields holds -- has fields and no
    /// record yet, which another pass over the same assembly may supply.
    Waiting,
}

/// Records where each of `assembly`'s types keeps its instance fields, in bytes
/// ([`Module::set_type_field_offsets`]), which is what pointer arithmetic on a field's address
/// reads: `p[1]` after `fixed (int* p = &o.A)` is the field that starts four bytes past `A`.
///
/// Passes over the assembly until a pass records nothing new, because a type can build on one
/// declared after it: its base, or a struct one of its fields holds.
fn record_field_offsets(
    module: &mut Module,
    assembly: &Assembly,
    type_offset: usize,
    type_index: &TypeNameIndex,
) {
    let type_defs: Vec<TypeDef<'_>> = assembly.type_defs().collect();
    let count = type_defs.len();
    let value_type_id = |token: Token| match token.table() {
        TYPE_DEF => (token.row() as usize)
            .checked_sub(1)
            .filter(|&row| row < count)
            .map(|row| (type_offset + row) as TypeId),
        TYPE_REF => type_index.get(&type_index_key(assembly, token)?).copied(),
        _ => None,
    };
    let mut settled = alloc::vec![false; count];
    loop {
        let mut progressed = false;
        for (local, type_def) in type_defs.iter().enumerate() {
            if settled[local] {
                continue;
            }
            let type_id = (type_offset + local) as TypeId;
            if let OffsetRecord::Settled =
                record_type_field_offsets(module, type_def, type_id, &value_type_id)
            {
                settled[local] = true;
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
}

/// Records where one type keeps its instance fields, in bytes, when its layout can be computed.
/// `value_type_id` names the type a `ValueType` token of the type's assembly resolves to.
///
/// The bytes are .NET's, in declaration order. A struct is laid out by the shared value-type rule
/// ([`lamella_metadata::layout_value_type`]: each field at its natural alignment, the size rounded
/// up to the largest). A class's own fields continue right after its base's last field, each at its
/// natural alignment, with no rounding between the two, as .NET places them on x64: a byte field
/// of a class whose base holds one byte sits at byte 1, a short after a base of an int and a byte
/// at byte 6, and a long after a base of three ints at byte 16. A struct field takes the size and
/// alignment recorded for its type. .NET's auto layout may also reorder a class's fields of
/// different sizes; this keeps their declaration order, as the AOT tier does.
///
/// A struct's declared packing and size are followed, and a fixed-size buffer's elements after its first
/// are slots of their own ([`TypeDef::repeated_field_count`]), each at its own byte.
///
/// A type is left without a record, and its fields cannot be walked, when its layout cannot be
/// computed exactly: explicit layout, or a class's `[StructLayout]` packing or size, which are not modeled
/// here; a generic base, whose fields are prepended only once it is lowered; a field whose type is
/// generic or does not resolve; or a base or struct field that has fields and no record. A type
/// with no instance fields gets none, because no field address can start a walk over it.
fn record_type_field_offsets(
    module: &mut Module,
    type_def: &TypeDef<'_>,
    type_id: TypeId,
    value_type_id: &dyn Fn(Token) -> Option<TypeId>,
) -> OffsetRecord {
    if type_def.is_explicit_layout()
        || (type_def.class_layout().is_some() && !type_def.is_value_type())
        || type_def.extends().table() == TYPE_SPEC
    {
        return OffsetRecord::Settled;
    }
    let Some(mut own) = type_def
        .fields()
        .filter(|field| !field.is_static())
        .map(|field| field.signature())
        .collect::<Option<Vec<SigType>>>()
    else {
        return OffsetRecord::Settled;
    };
    if let [first] = own.as_slice() {
        let first = first.clone();
        own.resize(type_def.repeated_field_count() as usize, first);
    }
    let slot_count = module.type_field_defaults(type_id).map_or(0, |defaults| defaults.len());
    if slot_count == 0 {
        return OffsetRecord::Settled;
    }
    let has_fields_unrecorded = |module: &Module, dependency: TypeId| {
        module.type_field_offsets(dependency).is_none()
            && module
                .type_field_defaults(dependency)
                .is_some_and(|defaults| !defaults.is_empty())
    };
    let (base_end, mut offsets) = match module.type_base(type_id) {
        Some(base) => match module.type_field_offsets(base) {
            Some(layout) => (
                layout.end(),
                (0..layout.slot_count())
                    .filter_map(|slot| layout.offset_of(slot))
                    .collect::<Vec<u32>>(),
            ),
            None if has_fields_unrecorded(module, base) => return OffsetRecord::Waiting,
            None => (0, Vec::new()),
        },
        None => (0, Vec::new()),
    };
    let waiting = core::cell::Cell::new(false);
    let target = executing_target_layout();
    let resolve = |field: &SigType| {
        let SigType::ValueType(token) = field else {
            return None;
        };
        let nested = value_type_id(*token)?;
        match module.type_field_offsets(nested) {
            Some(layout) => Some(TypeLayout {
                size: layout.end(),
                alignment: layout.alignment(),
                natural_alignment: layout.alignment(),
                unaligned: false,
                field_offsets: Vec::new(),
                reference_offsets: if holds_a_reference(module, nested, 0) { alloc::vec![0] } else { Vec::new() },
            }),
            None => {
                if has_fields_unrecorded(module, nested) {
                    waiting.set(true);
                }
                None
            }
        }
    };
    let unresolved = || {
        if waiting.get() {
            OffsetRecord::Waiting
        } else {
            OffsetRecord::Settled
        }
    };
    let (end, alignment) = if type_def.is_value_type() {
        let Ok(layout) = layout_declared_value_type(&own, type_def.declared_layout(), &target, &resolve) else {
            return unresolved();
        };
        offsets.extend(layout.field_offsets.iter().copied());
        (layout.size, layout.alignment)
    } else {
        let mut cursor = base_end;
        let mut alignment = 1;
        for field in &own {
            let Ok(shape) = layout_value_type(core::slice::from_ref(field), &target, &resolve)
            else {
                return unresolved();
            };
            let at = cursor.next_multiple_of(shape.alignment);
            offsets.push(at);
            cursor = at + shape.size;
            alignment = alignment.max(shape.alignment);
        }
        (cursor, alignment)
    };
    if offsets.len() == slot_count {
        module.set_type_field_offsets(type_id, end, alignment, &offsets);
        let inherited = slot_count.saturating_sub(own.len());
        let storage = (0..inherited)
            .map(|slot| module.type_field_storage(module.type_base(type_id)?, slot))
            .chain(own.iter().map(|field| field_storage(field, value_type_id)))
            .collect::<Option<Vec<_>>>();
        if let Some(storage) = storage {
            module.set_type_field_storage(type_id, &storage);
        }
    }
    OffsetRecord::Settled
}

/// Whether an instance field of value type `type_id` holds a reference, in itself or inside a struct it holds, as
/// far as the loader recorded the fields' storage.
fn holds_a_reference(module: &Module, type_id: TypeId, depth: u32) -> bool {
    use lamella_cil_runtime::module::FieldStorage;
    let slots = module.type_field_offsets(type_id).map_or(0, |layout| layout.slot_count());
    (0..slots).any(|slot| match module.type_field_storage(type_id, slot) {
        Some(FieldStorage::Reference) => true,
        Some(FieldStorage::ValueType(nested)) => depth < 32 && holds_a_reference(module, nested, depth + 1),
        _ => false,
    })
}

/// The declared storage of a field whose signature type is `sig` (ECMA-335 6th ed II.23.2.4): a sized
/// primitive by its width and signedness, a native int or unmanaged pointer, a value type by the id
/// `value_type_id` names it by, a reference; `None` for any other type, a generic one included.
fn field_storage(sig: &SigType, value_type_id: &dyn Fn(Token) -> Option<TypeId>) -> Option<lamella_cil_runtime::module::FieldStorage> {
    use lamella_cil_runtime::module::FieldStorage;
    Some(match sig {
        SigType::I1 => FieldStorage::Primitive(PrimKind::I1),
        SigType::U1 | SigType::Boolean => FieldStorage::Primitive(PrimKind::U1),
        SigType::I2 => FieldStorage::Primitive(PrimKind::I2),
        SigType::U2 | SigType::Char => FieldStorage::Primitive(PrimKind::U2),
        SigType::I4 | SigType::U4 => FieldStorage::Primitive(PrimKind::I4),
        SigType::I8 | SigType::U8 => FieldStorage::Primitive(PrimKind::I8),
        SigType::R4 => FieldStorage::Primitive(PrimKind::F4),
        SigType::R8 => FieldStorage::Primitive(PrimKind::F8),
        SigType::IntPtr | SigType::UIntPtr | SigType::Pointer(_) => FieldStorage::Native,
        SigType::ValueType(token) => FieldStorage::ValueType(value_type_id(*token)?),
        SigType::Object | SigType::String | SigType::Class(_) | SigType::SzArray(_) | SigType::Array { .. } => {
            FieldStorage::Reference
        }
        _ => return None,
    })
}

/// Records the byte size of every type a `sizeof` operand names (III.4.25), and of every
/// value type this assembly declares, so the interpreter's `sizeof` resolves the operand.
///
/// A value type's size is its shared [`lamella_metadata::Assembly::value_type_layout`]
/// (the one computation the AOT stack maps and the GC ref-map also consume) at the layout of the
/// tier about to execute ([`executing_target_layout`]). A `sizeof`
/// operand that names a primitive (a `TypeRef`/`TypeDef` to `System.Int32` etc., which csc
/// emits only in hand-written IL since it constant-folds `sizeof(primitive)`) gets its fixed
/// width; a struct operand is already covered by the value-type pass.
fn bind_type_sizes(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    value_type_tokens: &[Token],
    sizeof_tokens: &BTreeSet<Token>,
) {
    let target = executing_target_layout();
    for token in value_type_tokens {
        if let Ok(layout) = assembly.value_type_layout(*token, &target) {
            module.set_type_size(asm, *token, layout.size);
        }
    }
    for token in sizeof_tokens {
        if module.type_size(asm, *token).is_some() {
            continue;
        }
        if let Some(size) = assembly
            .type_token_name(*token)
            .and_then(|name| primitive_type_size(name.namespace, name.name, target.pointer_size))
        {
            module.set_type_size(asm, *token, size);
            continue;
        }
        if matches!(assembly.type_spec_signature(*token), Some(SigType::Pointer(_))) {
            module.set_type_size(asm, *token, target.pointer_size);
        }
    }
}

/// The fixed byte width of a primitive `System` type named by `sizeof`, or `None` if the
/// name is not a primitive. Mirrors the field widths the shared layout uses, so a
/// `sizeof(int)`-style token (hand-written IL; csc folds the C# form) agrees with .NET.
fn primitive_type_size(namespace: &str, name: &str, pointer_size: u32) -> Option<u32> {
    if namespace != "System" {
        return None;
    }
    Some(match name {
        "Boolean" | "SByte" | "Byte" => 1,
        "Int16" | "UInt16" | "Char" => 2,
        "Int32" | "UInt32" | "Single" => 4,
        "Int64" | "UInt64" | "Double" => 8,
        "IntPtr" | "UIntPtr" => pointer_size,
        _ => return None,
    })
}

/// The zero value an array's elements take (ECMA-335 III.4.20), when it can be decided HERE:
/// the numeric zero of a primitive element, or an enum element's underlying zero. The `newarr`
/// operand names the element type; a `System` primitive -- whether a program's `TypeRef` or the
/// corlib's own `TypeDef` (it defines `System.Int32` etc.) -- gets its numeric zero.
///
/// `None` means UNDECIDABLE AT LOAD, not "a reference": a user `TypeDef`, a non-primitive
/// `System` value type (`Decimal`, `DateTime`), a `TypeSpec` (array/generic) and an unrecognized
/// name all land here, and a struct's zero is a zero INSTANCE whose field layout is not computed
/// until [`build_field_layouts`] has run -- after this. `newarr` decides those at run time, where
/// every layout is known, and distinguishes a struct element (a zero instance) from a reference
/// element (null) by the value-type flag recorded at load.
///
fn array_element_default(
    assembly: &Assembly,
    element_type: Token,
    enum_zeros: &BTreeMap<String, Value>,
) -> Option<Value> {
    // An unmanaged pointer element is a native unsigned int (ECMA-335 6th ed I.12.1.1.1), so `new
    // int*[n]` holds n native int zeros, the null pointer, as an array is zero-initialized (II.13.2).
    if let Some(SigType::Pointer(_)) = assembly.type_spec_signature(element_type) {
        return Some(Value::NativeInt(0));
    }
    let name = assembly.type_token_name(element_type)?;
    if let Some(zero) = type_index_key(assembly, element_type).and_then(|key| enum_zeros.get(&key)) {
        return Some(zero.clone());
    }
    if name.namespace != "System" {
        return None;
    }
    Some(match name.name {
        "Int32" | "UInt32" | "Int16" | "UInt16" | "SByte" | "Byte" | "Boolean" | "Char" => {
            Value::Int32(0)
        }
        "Int64" | "UInt64" => Value::Int64(0),
        #[cfg(feature = "float")]
        "Single" => Value::Single(0.0),
        #[cfg(feature = "float")]
        "Double" => Value::Float(0.0),
        "IntPtr" | "UIntPtr" => Value::NativeInt(0),
        _ => return None,
    })
}

/// The representative evaluation-stack [`Value`] kind a `System` primitive value type loads
/// as (a zero of that kind), or `None` for a non-primitive name. Mirrors the widening in
/// [`array_element_default`] (`bool`/`char`/`int16`/... share `Value::Int32`), so the kind a
/// primitive's elements take maps back to the one primitive whose canonical token represents
/// it -- `System.Int32` for the `Int32`-kind family, etc. This keys
/// [`Module::set_primitive_type_token`] so `System.Array.GetValue` can stamp a boxed element
/// with a real value-type identity.
fn primitive_value_kind(namespace: &str, name: &str) -> Option<Value> {
    if namespace != "System" {
        return None;
    }
    Some(match name {
        "Int32" => Value::Int32(0),
        "Int64" => Value::Int64(0),
        #[cfg(feature = "float")]
        "Single" => Value::Single(0.0),
        #[cfg(feature = "float")]
        "Double" => Value::Float(0.0),
        "IntPtr" | "UIntPtr" => Value::NativeInt(0),
        _ => return None,
    })
}

/// How a type's base resolves for instance-field layout: a same-assembly base (a local index,
/// recursed in this pass), a cross-assembly base already loaded (its full field layout inherited
/// directly), or no base. Mirrors [`BaseVtable`] -- the field layout needs the SAME cross-assembly
/// resolution the vtable does, so a program class extending a corlib class (e.g. a user exception
/// extending `System.Exception`) carries the base's instance fields ahead of its own.
enum BaseFields {
    /// A same-assembly base at this local index -- its layout is computed in this same pass.
    Local(usize),
    /// A previously loaded (cross-assembly) base's full field defaults, prepended to this type's
    /// own fields so the derived instance reserves the base's slots first.
    Extern(Vec<Value>),
    /// No (or an unresolvable) base: the layout is this type's own fields only.
    None,
}

/// Resolves type `local`'s base for field layout (see [`BaseFields`]). The same resolution
/// [`resolve_base_vtable`] uses: a same-assembly `TypeDef` base is a local index; a `TypeRef`
/// base resolves by qualified name through `type_index` (to a local index if inside this load's
/// own range, else a previously loaded type whose stored field defaults seed this layout).
fn resolve_base_fields(
    module: &Module,
    assembly: &Assembly,
    type_offset: usize,
    type_index: &TypeNameIndex,
    extends: &[Token],
    local: usize,
) -> BaseFields {
    if let Some(base) = base_type_id(extends[local], extends.len()) {
        return BaseFields::Local(base);
    }
    let extends_token = extends[local];
    if extends_token.table() != TYPE_REF {
        return BaseFields::None;
    }
    let Some(global) = assembly
        .type_token_full_name(extends_token)
        .and_then(|(namespace, name)| type_index.get(&type_key(&namespace, &name)).copied())
    else {
        return BaseFields::None;
    };
    if let Some(base_local) = (global as usize)
        .checked_sub(type_offset)
        .filter(|&i| i < extends.len() && i != local)
    {
        return BaseFields::Local(base_local);
    }
    match module.type_field_defaults(global) {
        Some(defaults) => BaseFields::Extern(defaults),
        None => BaseFields::None,
    }
}

/// The token of a slot that no field declares: an element of a fixed-size buffer after its first.
const NO_FIELD: Token = Token::new(FIELD, 0);

/// Computes each type's full instance-field layout (base fields first, then own) and
/// binds each own field token to its cumulative slot, so a derived instance carries
/// its inherited fields at the same slots its base uses.
fn build_field_layouts(
    module: &mut Module,
    assembly: &Assembly,
    asm: u8,
    type_offset: usize,
    type_index: &TypeNameIndex,
    extends: &[Token],
    own_fields: &[Vec<(Token, Value, Option<Token>)>],
    field_index: &mut FieldNameIndex,
    instance_field_keys: &BTreeMap<u32, String>,
) {
    let bases: Vec<BaseFields> = (0..extends.len())
        .map(|local| resolve_base_fields(module, assembly, type_offset, type_index, extends, local))
        .collect();
    let mut memo: Vec<Option<Vec<Value>>> = alloc::vec![None; extends.len()];
    for local in 0..extends.len() {
        let full = field_layout(local, &bases, own_fields, &mut memo);
        let base_count = full.len() - own_fields[local].len();
        for (index, (token, _, _)) in own_fields[local].iter().enumerate() {
            if *token == NO_FIELD {
                continue;
            }
            let slot = (base_count + index) as u32;
            module.bind_field(asm, *token, slot);
            if let Some(key) = instance_field_keys.get(&token.0) {
                bind_runtime_field(module, key, slot);
                field_index.instances.insert(key.clone(), slot);
            }
        }
        module.set_type_field_defaults((type_offset + local) as u32, full);
    }
}

/// Finishes every type whose base is a CONSTRUCTED GENERIC (see [`GenericBaseHeir`]), now that
/// the monomorphizer has emitted the base instantiation and the identity exists.
///
/// Four things are replaced, and they are the four the ordinary walk could not compute:
///
///
fn relink_generic_base_heirs(
    module: &mut Module,
    heirs: &[GenericBaseHeir<'_>],
    lowering: &monomorphize::Lowering,
) {
    let mut done: Vec<bool> = heirs.iter().map(|_| false).collect();
    for _ in 0..heirs.len() {
        let mut progressed = false;
        for (position, heir) in heirs.iter().enumerate() {
            if done[position] {
                continue;
            }
            let base = match heir.base {
                HeirBase::Constructed(extends) => generic_base_of(heir, extends, lowering),
                HeirBase::Relinked(base) => heirs
                    .iter()
                    .position(|other| other.type_id == base)
                    .is_none_or(|ancestor| done[ancestor])
                    .then_some(base),
            };
            let Some(base) = base else {
                if matches!(heir.base, HeirBase::Constructed(_)) {
                    done[position] = true;
                    progressed = true;
                }
                continue;
            };
            done[position] = true;
            progressed = true;
            relink_one(module, heir, base);
        }
        if !progressed {
            break;
        }
    }
    // Each class above has a new dispatch map, without its own answers to the calls of virtual generic methods.
    #[cfg(feature = "generics")]
    lowering.answer_generic_calls(module);
}

/// Moves every field reference another assembly bound by NAME to a relinked heir's own field onto the
/// slot the field now has, and the name index with it.
///
/// `build_field_layouts` publishes each instance field under its qualified name, and a later
/// assembly's `MemberRef` copies that slot when THAT assembly loads, which is before the monomorphizer
/// and the relink can run. The relink then shifts a heir's own fields up past its base's, so a program
/// reading a library's `class Reading : Sample<int> { public int Own; }` held the pre-shift slot and
/// read the base's first field.
fn rebind_relinked_field_refs(
    module: &mut Module,
    heirs: &[GenericBaseHeir<'_>],
    sources: &[monomorphize::DefinitionSource<'_>],
    field_index: &mut FieldNameIndex,
) {
    let mut moved: BTreeMap<String, u32> = BTreeMap::new();
    for heir in heirs {
        for ((token, _, _), key) in heir.own_fields.iter().zip(&heir.own_field_keys) {
            let (Some(key), Some(slot)) = (key, module.field_slot(heir.asm, *token)) else {
                continue;
            };
            if field_index.instances.get(key) != Some(&slot) {
                field_index.instances.insert(key.clone(), slot);
                moved.insert(key.clone(), slot);
            }
        }
    }
    if moved.is_empty() {
        return;
    }
    for source in sources {
        let assembly = &source.assembly;
        for row in 1..=u32::from(u16::MAX) {
            let Some(member) = assembly.member_ref(row) else {
                break;
            };
            if !member.is_field() {
                continue;
            }
            let (Some((namespace, type_name)), Some(field)) =
                (assembly.type_token_full_name(member.parent()), member.name())
            else {
                continue;
            };
            if let Some(&slot) = moved.get(&field_key(&namespace, &type_name, field)) {
                module.bind_field(source.asm, Token::new(MEMBER_REF, row), slot);
            }
        }
    }
}

/// Rewrites one heir's base link, field layout, vtable and dispatch maps against `base` -- the
/// identity its `extends` names, now that it exists.
fn relink_one(module: &mut Module, heir: &GenericBaseHeir<'_>, base: TypeId) {
    {
        module.set_type_base(heir.type_id, Some(base));

        if let Some(base_handle) = module.type_handle_of(base) {
            if let Some(mut record) = module.reflect_type_of_type(heir.type_id) {
                record.base_handle = base_handle;
                if let Some(handle) = module.type_handle_of(heir.type_id) {
                    module.bind_reflect_type(handle, record);
                }
            }
        }

        let mut defaults = module.type_field_defaults(base).unwrap_or_default();
        let base_count = defaults.len();
        for (index, (token, zero, _)) in heir.own_fields.iter().enumerate() {
            module.bind_field(heir.asm, *token, (base_count + index) as u32);
            defaults.push(zero.clone());
        }
        module.set_type_field_defaults(heir.type_id, defaults);

        let mut table = module.vtable_slot_keys(base).unwrap_or_default();
        let mut slots: Vec<(MethodId, u32)> = Vec::new();
        for method in &heir.virtuals {
            let key = sig_encode(
                &heir.assembly,
                &method.name,
                &method.params,
                method.generic_arity,
                &[],
            );
            let overridden = (!method.newslot)
                .then(|| lamella_metadata::overridden_slot(&table, |(slot, _)| *slot == key))
                .flatten();
            let slot = match overridden {
                Some(slot) => {
                    table[slot].1 = method.id;
                    slot as u32
                }
                None => {
                    table.push((key, method.id));
                    (table.len() - 1) as u32
                }
            };
            slots.push((method.id, slot));
        }
        module.set_vtable_slot_keys(heir.type_id, table.clone());
        if !table.is_empty() {
            module.set_vtable(heir.type_id, table.iter().map(|(_, id)| *id).collect());
        }
        for (method, slot) in slots {
            module.bind_method_slot(method, slot);
        }

        let mut virtuals: BTreeMap<String, MethodId> = module.sig_method_keys(base).into_iter().collect();
        #[cfg(feature = "generics")]
        virtuals.retain(|key, _| GenericCall::read(key).is_none());
        for method in &heir.virtuals {
            insert_virtual_dispatch_entry(
                &mut virtuals,
                sig_encode(&heir.assembly, &method.name, &method.params, method.generic_arity, &[]),
                method.id,
                method.newslot,
                &heir.relisted,
            );
        }
        if !virtuals.is_empty() {
            module.set_sig_methods(heir.type_id, virtuals);
        }
        let mut nonvirtuals: BTreeMap<String, MethodId> =
            module.sig_method_keys_nonvirtual(base).into_iter().collect();
        for method in &heir.nonvirtuals {
            nonvirtuals.insert(
                sig_encode(&heir.assembly, &method.name, &method.params, method.generic_arity, &[]),
                method.id,
            );
        }
        if !nonvirtuals.is_empty() {
            module.set_sig_methods_nonvirtual(heir.type_id, nonvirtuals);
        }
    }
}

/// The module id of the instantiation a heir's `extends` `TypeSpec` names, or `None` when the
/// monomorphizer emitted no such instantiation.
///
/// Resolution is by CANONICAL NAME through `lamella_generics`, which is the identity the
/// monomorphizer records its emitted types under -- so the two sides agree by construction rather
/// than by a second spelling kept in step by hand.
#[cfg(feature = "generics")]
fn generic_base_of(
    heir: &GenericBaseHeir<'_>,
    extends: Token,
    lowering: &monomorphize::Lowering,
) -> Option<TypeId> {
    if let Some(type_id) = lowering.same_named_base(heir.asm, extends) {
        return type_id;
    }
    let signature = heir.assembly.type_spec_signature(extends)?;
    let name = lamella_generics::spell_sig(&heir.assembly, &signature)?;
    lowering.type_named(&name)
}

/// The capability-off answer: nothing was monomorphized, so no `TypeSpec` base has an identity to
/// be relinked to and every heir stays exactly where the ordinary walk left it.
#[cfg(not(feature = "generics"))]
fn generic_base_of(
    _heir: &GenericBaseHeir<'_>,
    _extends: Token,
    _lowering: &monomorphize::Lowering,
) -> Option<TypeId> {
    None
}

/// The memoized full field layout (zero values) of `type_id`: its base's layout
/// followed by its own instance fields.
fn field_layout(
    type_id: usize,
    bases: &[BaseFields],
    own_fields: &[Vec<(Token, Value, Option<Token>)>],
    memo: &mut [Option<Vec<Value>>],
) -> Vec<Value> {
    if let Some(layout) = &memo[type_id] {
        return layout.clone();
    }
    let mut layout = match &bases[type_id] {
        BaseFields::Local(base) => field_layout(*base, bases, own_fields, memo),
        BaseFields::Extern(defaults) => defaults.clone(),
        BaseFields::None => Vec::new(),
    };
    layout.extend(
        own_fields[type_id]
            .iter()
            .map(|(_, default, _)| default.clone()),
    );
    memo[type_id] = Some(layout.clone());
    layout
}

/// A virtual method declared by a type, for vtable construction.
#[derive(Clone)]
struct VirtualMethod {
    id: MethodId,
    name: String,
    params: Vec<SigType>,
    newslot: bool,
    /// How many type parameters the method itself declares, or 0. Part of the dispatch key, and
    /// II.9.9 makes it part of the OVERRIDE relation too: "the number of generic parameters shall
    /// match exactly those of the overridden method". Carried here because `sig_encode` is computed
    /// from this struct on one side of a dispatch and from a signature on the other, and the two
    /// have to agree.
    generic_arity: u32,
}

/// One slot of a vtable under construction: the virtual method's signature key
/// ([`sig_encode`] of name + parameter types, to match an override to the slot it overrides)
/// and the current most-derived implementation. The key (rather than name + params) is what a
/// cross-assembly base seeds into a derived vtable, so both same-assembly and cross-assembly
/// override matching compare the one stable key.
#[derive(Clone)]
struct VtableSlot {
    key: String,
    method: MethodId,
}

/// Whether a type extends `System.MulticastDelegate` / `System.Delegate` -- i.e. is a
/// delegate type, whose runtime-provided `.ctor` / `Invoke` the loader records.
pub(crate) fn is_delegate_type(assembly: &Assembly, extends: Token) -> bool {
    let base_name = if extends.table() == TYPE_REF {
        assembly.type_ref(extends.row()).and_then(|type_ref| type_ref.name())
    } else if extends.table() == TYPE_DEF {
        assembly.type_def(extends.row()).and_then(|type_def| type_def.name())
    } else {
        return false;
    };
    base_name.is_some_and(|name| matches!(name.name, "MulticastDelegate" | "Delegate"))
}

/// Whether a type extends `System.Enum` -- i.e. is an enum, whose literal constants the
/// loader records (by value) so `Enum.ToString` can name them.
/// Records the `[DllImport]` target of a bodyless PinvokeImpl method, when its signature
/// is within the supported marshaling surface: integer/char/bool parameters (each rides
/// the host call's 64-bit scalar slot), `string` parameters under the ANSI (or default)
/// charset, and a `void`/32-bit-integer return. A method outside that surface records
/// nothing and its call site keeps trapping as unresolved -- the honest partial surface.
fn bind_pinvoke_target(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    token: Token,
    method: &lamella_metadata::Method,
) {
    let rid = token.row();
    let (Some(entry), Some(dll)) = (assembly.pinvoke_import(rid), assembly.pinvoke_module(rid))
    else {
        return;
    };
    if matches!(
        assembly.pinvoke_charset(rid),
        Some(lamella_metadata::CharSet::Unicode | lamella_metadata::CharSet::Auto)
    ) {
        return;
    }
    let Some(signature) = method.signature() else {
        return;
    };
    let mut param_kinds = Vec::with_capacity(signature.parameters.len());
    for parameter in &signature.parameters {
        param_kinds.push(match parameter {
            SigType::Boolean
            | SigType::Char
            | SigType::I1
            | SigType::U1
            | SigType::I2
            | SigType::U2
            | SigType::I4
            | SigType::U4
            | SigType::I8
            | SigType::U8 => PInvokeParam::Scalar,
            SigType::String => PInvokeParam::AnsiString,
            _ => return,
        });
    }
    let returns = match signature.return_type {
        SigType::Void => PInvokeReturn::Void,
        SigType::Boolean | SigType::I1 | SigType::U1 | SigType::I2 | SigType::U2
        | SigType::I4 | SigType::U4 => PInvokeReturn::Int32,
        _ => return,
    };
    module.bind_pinvoke_target(
        asm,
        token.0,
        PInvokeTarget {
            module: String::from(dll),
            entry: String::from(entry),
            params: param_kinds,
            returns,
        },
    );
}

/// Registers a type-initialization trigger for a constructor without a managed body.
/// Its original token stays unbound so the call reaches the external target, or traps
/// if none is supplied. Each closed generic type gets its own trigger and initialization state.
fn register_external_static_ctor(module: &mut Module, asm: u8, token: Token, type_id: TypeId) -> MethodId {
    let mut raw = alloc::vec![0x1a, 0x28];
    raw.extend_from_slice(&token.0.to_le_bytes());
    raw.push(0x2a);
    let id = module.add_method(asm, ram_cil(&raw), 0);
    module.set_method_type(id, type_id);
    module.add_static_ctor(id);
    id
}

fn is_enum_type(assembly: &Assembly, extends: Token) -> bool {
    assembly
        .type_token_name(extends)
        .is_some_and(|name| name.namespace == "System" && name.name == "Enum")
}

/// Whether a method is a FINALIZER: it overrides System.Object's `Finalize`, which is what a
/// destructor compiles to -- named `Finalize`, no parameters but `this`, virtual, and NOT a new slot.
///
/// The flags are the rule, not the name. A plain `void Finalize()` HIDES System.Object's rather than
/// overriding it (ECMA-334 17.12), so it opens no finalizer and the collector never calls it.
/// The eager load walk and the monomorphizer both ask this, so a generic type's destructor is
/// recorded for each instantiation by the same rule as any other type's.
pub(crate) fn overrides_finalize(name: &str, arg_count: u16, is_virtual: bool, newslot: bool) -> bool {
    name == "Finalize" && arg_count == 1 && is_virtual && !newslot
}

/// Whether a type is one of the two special CLI base classes that extend a value-type base yet are
/// themselves REFERENCE types: `System.ValueType` and `System.Enum`. The generic `is_value_type()`
/// predicate (extends `ValueType`/`Enum`) flags them, but only a CONCRETE struct/enum deriving from
/// them is a value type -- these two bases are not (III.4.2). Excluding them keeps `Enum`'s
/// inherited instance methods (`HasFlag` / `ToString(format)`) dispatching on a boxed receiver as a
/// reference, rather than being unboxed to a bare managed pointer -- which strips the enum's type
/// identity, so the formatter can no longer name the constant.
fn is_special_reference_base(name: Option<TypeName<'_>>) -> bool {
    name.is_some_and(|name| name.namespace == "System" && matches!(name.name, "ValueType" | "Enum"))
}

/// Whether `method` is `Lamella.Runtime.Clock::SetTicks(long)` -- the managed wall clock's setter,
/// which an embedder installs the time through.
///
/// Matched on the declaring type's FULL name and the parameter shape, not the member name alone:
/// `SetTicks` is an ordinary identifier and a program is free to declare its own. The one-argument
/// overload is the one recorded, because the two-argument form names a `ClockSource` a runtime
/// caller has no basis to choose -- an embedder that knows its source calls the managed surface
/// directly and says so.
/// Whether `method` is `Lamella.Runtime.Clock::SourceCode()` -- the read half of the wall-clock
/// door, answering the source as its underlying int so a caller need not name the managed enum.
fn is_wall_clock_source(type_def: &TypeDef<'_>, method: &Method<'_>) -> bool {
    method.name() == Some("SourceCode")
        && is_wall_clock_type(type_def)
        && parameters_of(method.signature().as_ref()).is_empty()
}

/// Whether `type_def` is `Lamella.Runtime.Clock`. Matched on the FULL name: `SetTicks` and
/// `SourceCode` are ordinary identifiers and a program is free to declare its own.
fn is_wall_clock_type(type_def: &TypeDef<'_>) -> bool {
    type_def
        .name()
        .is_some_and(|name| name.namespace == "Lamella.Runtime" && name.name == "Clock")
}

// The two-argument dispatcher accepts a list taken from another thread.
// Earlier libraries have a single argument and own their queues exclusively.
fn is_task_dispatch(type_def: &TypeDef<'_>, method: &Method<'_>) -> bool {
    method.name() == Some("Dispatch")
        && type_def.name().is_some_and(|name| name.namespace == "System.Threading.Tasks" && name.name == "Task")
        && method.is_static()
        && arg_count(method) == 2
}

// Before a wait. It takes the limit that the interpreter can change.
fn is_task_run_put_off(type_def: &TypeDef<'_>, method: &Method<'_>) -> bool {
    method.name() == Some("RunPutOff")
        && type_def.name().is_some_and(|name| name.namespace == "System.Threading.Tasks" && name.name == "Task")
        && method.is_static()
        && arg_count(method) == 1
}

// In front of the callbacks of a task behind its first. It takes the limit
// that the interpreter can change.
fn is_task_taken_over(type_def: &TypeDef<'_>, method: &Method<'_>) -> bool {
    method.name() == Some("TakenOver")
        && type_def.name().is_some_and(|name| name.namespace == "System.Threading.Tasks" && name.name == "Task")
        && method.is_static()
        && arg_count(method) == 2
}

// It takes the list of tasks and the state of its thread by reference.
fn is_task_invoke(type_def: &TypeDef<'_>, method: &Method<'_>) -> bool {
    method.name() == Some("Invoke")
        && type_def.name().is_some_and(|name| name.namespace == "System.Threading.Tasks" && name.name == "Task")
        && method.is_static()
        && arg_count(method) == 3
}

/// The runtime passes the existing Thread object back to the class library.
fn is_finalizer_reset(type_def: &TypeDef<'_>, method: &Method<'_>) -> bool {
    method.name() == Some("ResetFinalizerThread")
        && type_def.name().is_some_and(|name| name.namespace == "System.Threading" && name.name == "Thread")
        && method.is_static()
        && arg_count(method) == 1
}

/// Whether `type_def` is `System.Threading.Interlocked`, whose members are one step to every other thread
/// ([`lamella_cil_runtime::Module::mark_uninterrupted`]).
fn is_interlocked_type(type_def: &TypeDef<'_>) -> bool {
    type_def
        .name()
        .is_some_and(|name| name.namespace == "System.Threading" && name.name == "Interlocked")
}

/// Whether the static constructor of `type_def` ends before its method `method` begins (ECMA-335 6th ed II.10.5.3.1,
/// [`lamella_cil_runtime::Module::mark_initializes_class`]).
pub(crate) fn initializes_its_class(type_def: &TypeDef<'_>, method: &Method<'_>) -> bool {
    !type_def.is_before_field_init()
        && method.name() != Some(".cctor")
        && (method.is_static() || method.name() == Some(".ctor") || type_def.is_value_type())
}

/// Whether `type_def` is `Lamella.Hardware.PinEvents`. Matched on the FULL name, exactly as the
/// clock's is: `Dispatch` is an ordinary identifier and a program is free to declare its own.
fn is_pin_events_type(type_def: &TypeDef<'_>) -> bool {
    type_def
        .name()
        .is_some_and(|name| name.namespace == "Lamella.Hardware" && name.name == "PinEvents")
}

/// Whether `method` is `Lamella.Hardware.PinEvents::Dispatch(int, bool)` -- the door a queued
/// pin-change event reaches managed code through.
///
/// The parameter shape is matched as well as the name because it is the runtime's own calling
/// convention: the token crosses as an `int` and the pad level as a `bool`, which is an I4 slot
/// (III.1.1.1). A future overload would be a different contract and must not silently bind here.
fn is_pin_event_dispatch(type_def: &TypeDef<'_>, method: &Method<'_>) -> bool {
    method.name() == Some("Dispatch")
        && is_pin_events_type(type_def)
        && matches!(
            parameters_of(method.signature().as_ref()),
            [SigType::I4, SigType::Boolean]
        )
}

/// Whether `method` is `Lamella.Hardware.PinEvents::ReportLost()` -- the overflow half of the same
/// door, called once per drain that dropped something rather than once per event.
fn is_pin_event_lost(type_def: &TypeDef<'_>, method: &Method<'_>) -> bool {
    method.name() == Some("ReportLost")
        && is_pin_events_type(type_def)
        && parameters_of(method.signature().as_ref()).is_empty()
}

fn is_wall_clock_setter(
    type_def: &TypeDef<'_>,
    method: &Method<'_>,
) -> bool {
    if method.name() != Some("SetTicks") {
        return false;
    }
    if !is_wall_clock_type(type_def) {
        return false;
    }
    matches!(parameters_of(method.signature().as_ref()), [SigType::I8])
}

/// Whether the type `type_token` (a `TypeDef`) carries `[System.FlagsAttribute]`, by scanning its
/// custom attributes (II.22.10) for one whose constructor's declaring type is named
/// `FlagsAttribute`. The attribute type lives in another assembly (the program references
/// `[ref]System.FlagsAttribute`), so the match is on the resolved declaring-type NAME, exactly as
/// [`Assembly::param_array_params`] matches `ParamArrayAttribute`.
fn has_flags_attribute(assembly: &Assembly, type_token: Token) -> bool {
    assembly.custom_attributes(type_token).any(|attribute| {
        assembly
            .resolve_method(attribute.constructor)
            .and_then(|ctor| ctor.declaring_type)
            .is_some_and(|name| name.namespace == "System" && name.name == "FlagsAttribute")
    })
}

/// Whether the method `method_token` carries `[Lamella.Runtime.RuntimeProvided]` -- the managed
/// corlib's marker for a method whose (empty) body is a placeholder for a native runtime intrinsic
/// (`Console.WriteLine`, `Buffer.BlockCopyInternal`, `Marshal.__ReadByte`, ...). The loader binds
/// such a method to its [`bcl_intrinsic`] instead of running the placeholder body. Mirrors
/// [`has_flags_attribute`]; the attribute type is defined by the corlib itself.
/// What an unbound `[RuntimeProvided]` seam means for a caller that reaches it -- the disposition
/// the AOT tier's census already reports, answered for the INTERPRETER tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeamDisposition {
    /// The seam declares `[Lamella.Runtime.IntendedDefault]`: a build that does not implement it is
    /// still CORRECT, because the default IS the answer (a capability probe that reports absence).
    Intended,
    /// The seam declares nothing: its placeholder body answers a constant -- 0, false, null -- that
    /// the caller cannot tell from a real result. Every row of this kind is a silent wrong answer
    /// waiting for a caller, and the reason this report exists.
    Silent,
}

/// One `[RuntimeProvided]` method this build binds to no intrinsic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnboundSeam {
    /// The declaring type's namespace.
    pub namespace: String,
    /// The declaring type's name.
    pub type_name: String,
    /// The method's name.
    pub method: String,
    /// The parameter types, encoded by [`encode_sig_type`].
    ///
    /// **WITHOUT THIS THE REPORT CANNOT BE ACTED ON, WHICH IS WHAT IT IS FOR.** `Math::Abs` has
    /// four overloads and only the `double` one is a seam; `Math::Log` has two and BOTH are, so the
    /// name alone printed one line twice with nothing to tell them apart. The decision this report
    /// exists to support -- intrinsic, or `[IntendedDefault]` -- is a decision about a SIGNATURE,
    /// and a list of names asks a reader to go find out which overload was meant.
    pub params: Vec<String>,
    /// The return type, same encoding. It is not part of overload identity in C#, but it IS what
    /// says whether a silent seam hands back a zero, a null, or nothing at all -- which is the
    /// difference between a wrong answer and a no-op.
    pub returns: String,
    /// What the absence means -- see [`SeamDisposition`].
    pub disposition: SeamDisposition,
}

impl fmt::Display for UnboundSeam {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}.{}::{}({}) -> {}",
            self.namespace,
            self.type_name,
            self.method,
            self.params.join(", "),
            self.returns
        )
    }
}

/// Every `[RuntimeProvided]` seam in `assembly` that THIS build binds to no intrinsic, in metadata
/// order.
///
/// # Why this exists
///
/// The loader binds a runtime-supplied method to its intrinsic, and where there is none it keeps the
/// managed placeholder body on purpose -- so a seam with no implementation YET is not dropped from
/// the type. The cost of that kindness is silence: the method then answers 0 / false / null forever,
/// and nothing distinguishes it from one that ran. `[IntendedDefault]` is the declaration that the
/// silence is correct; this report is how the ones with no such declaration become visible instead
/// of being counted by hand.
///
/// # Why it cannot drift from the loader
///
/// It asks the same two questions of the same metadata, through the same functions the binding site
/// calls -- `is_runtime_provided` and [`bcl_intrinsic`], with the same arguments. A seam this
/// reports as unbound is a seam the loader leaves unbound, by construction rather than by a
/// parallel rule someone has to keep in step. A separate walk that re-derived either answer would be
/// the exact shape that let the array-descriptor readers disagree for a month.
#[must_use]
pub fn unbound_seams(assembly: &Assembly) -> Vec<UnboundSeam> {
    let mut seams = Vec::new();
    let mut method_row: u32 = 0;
    for type_def in assembly.type_defs() {
        let declaring = type_def.name();
        let is_delegate = is_delegate_type(assembly, type_def.extends());
        for method in type_def.methods() {
            method_row += 1;
            let token = Token::new(METHOD_DEF, method_row);
            if is_delegate {
                continue;
            }
            if !(method.is_runtime_impl() || assembly.is_runtime_provided(token)) {
                continue;
            }
            let Some(declaring) = declaring else { continue };
            if monomorphize::construct::is_the_member(declaring, &method) {
                continue;
            }
            let name = method.name().unwrap_or("");
            let signature = method.signature();
            if bcl_intrinsic(
                declaring.namespace,
                declaring.name,
                name,
                signature.as_ref(),
            )
            .is_some()
            {
                continue;
            }
            seams.push(UnboundSeam {
                namespace: declaring.namespace.into(),
                type_name: declaring.name.into(),
                method: name.into(),
                params: signature
                    .as_ref()
                    .map(|sig| {
                        sig.parameters
                            .iter()
                            .map(|param| encode_sig_type(assembly, param))
                            .collect()
                    })
                    .unwrap_or_default(),
                returns: signature
                    .as_ref()
                    .map_or_else(String::new, |sig| encode_sig_type(assembly, &sig.return_type)),
                disposition: if assembly.is_intended_default(token) {
                    SeamDisposition::Intended
                } else {
                    SeamDisposition::Silent
                },
            });
        }
    }
    seams
}

/// Whether every `[RuntimeProvided]` seam `assembly` declares has an implementation in a runtime
/// whose registered intrinsic ids are `available` -- the question "is this corlib legal on THAT
/// board", answered against the board's own listing rather than against this process's features.
///
/// # Why it takes an id set instead of reading the local build
///
/// [`unbound_seams`] answers for the runtime it is COMPILED INTO, which is exactly right for the
/// seam-honesty gate and exactly wrong for a host asking about a device. A board's surface arrives
/// as DATA -- the intrinsic-id listing in its Lamella Link `PROFILE_MANIFEST` -- and no amount of
/// inspecting the local feature set consults it.
///
/// Legality is a SUBSET test, so it is not symmetric: a smaller corlib profile is legal on a richer
/// firmware and uses less of it; the reverse never holds. The failure it prevents is silent -- the
/// loader keeps a `[RuntimeProvided]` placeholder when no intrinsic matches, so a corlib demanding
/// more than the firmware implements does not fail to load, it answers 0 / false / null forever.
///
/// # The honesty this cannot provide by itself
///
/// [`bcl_intrinsic`] is `#[cfg]`-gated, so a build of THIS crate that lacks a capability cannot
/// resolve that capability's seams to an id at all. Those land in [`SeamLegality::indeterminate`]
/// rather than being silently treated as "needs nothing" -- which would UNDER-report the demand and
/// make an illegal pairing look legal, in the same silent direction as the defect above. **A caller
/// that gets a non-empty `indeterminate` has not certified anything**; run the query from a
/// full-surface build, where every seam resolves.
#[must_use]
pub fn seam_legality(assembly: &Assembly, available: &BTreeSet<u32>) -> SeamLegality {
    let mut legality = SeamLegality::default();
    let mut method_row: u32 = 0;
    for type_def in assembly.type_defs() {
        let declaring = type_def.name();
        let is_delegate = is_delegate_type(assembly, type_def.extends());
        for method in type_def.methods() {
            method_row += 1;
            let token = Token::new(METHOD_DEF, method_row);
            if is_delegate {
                continue;
            }
            if !(method.is_runtime_impl() || assembly.is_runtime_provided(token)) {
                continue;
            }
            let Some(declaring) = declaring else { continue };
            if monomorphize::construct::is_the_member(declaring, &method) {
                continue;
            }
            let name = method.name().unwrap_or("");
            let signature = method.signature();
            let seam = UnboundSeam {
                namespace: declaring.namespace.into(),
                type_name: declaring.name.into(),
                method: name.into(),
                params: signature
                    .as_ref()
                    .map(|sig| {
                        sig.parameters
                            .iter()
                            .map(|param| encode_sig_type(assembly, param))
                            .collect()
                    })
                    .unwrap_or_default(),
                returns: signature
                    .as_ref()
                    .map_or_else(String::new, |sig| encode_sig_type(assembly, &sig.return_type)),
                disposition: if assembly.is_intended_default(token) {
                    SeamDisposition::Intended
                } else {
                    SeamDisposition::Silent
                },
            };
            match bcl_intrinsic(declaring.namespace, declaring.name, name, signature.as_ref()) {
                Some((_, id)) => {
                    if !available.contains(&id) {
                        legality.unmet.push(seam);
                    }
                }
                None => legality.indeterminate.push(seam),
            }
        }
    }
    legality
}

/// The verdict of [`seam_legality`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SeamLegality {
    /// Seams whose intrinsic the runtime does NOT register: the corlib is illegal on it, and every
    /// one of these would answer a constant rather than fail to load.
    pub unmet: Vec<UnboundSeam>,
    /// Seams this build could not resolve to an intrinsic id, because its own `#[cfg]` gates
    /// compiled the resolver arm out. **Nothing is certified while this is non-empty.**
    pub indeterminate: Vec<UnboundSeam>,
}

impl SeamLegality {
    /// Whether the corlib is legal on that runtime AND this build was able to say so.
    #[must_use]
    pub fn is_certified_legal(&self) -> bool {
        self.unmet.is_empty() && self.indeterminate.is_empty()
    }
}

fn has_runtime_provided_attribute(assembly: &Assembly, method_token: Token) -> bool {
    assembly.is_runtime_provided(method_token)
}

/// Records an enum's underlying type from its `value__` field -- ECMA-335 II.14.3 gives an enum
/// exactly one instance field, and its type is the underlying type: the width, the sign, and that
/// the type is an enum at all.
///
/// The member constants carry the same facts, but only for an enum with a member whose value
/// fits the `i64` that [`constant_as_i64`] returns: an enum with no members has none, and a
/// `ulong` constant above `long.MaxValue` does not fit. `value__` answers for both.
fn record_enum_underlying(module: &mut Module, asm: u8, type_token: u32, signature: Option<SigType>) {
    let (width, unsigned) = match signature {
        Some(SigType::I1) => (1, false),
        // A `bool` or `char` underlying type (ECMA-335 6th ed II.14.3) is unsigned (I.8.2.2), as the
        // constants path reads it too ([`enum_constant_is_unsigned`]).
        Some(SigType::U1 | SigType::Boolean) => (1, true),
        Some(SigType::I2) => (2, false),
        Some(SigType::U2 | SigType::Char) => (2, true),
        Some(SigType::I4) => (4, false),
        Some(SigType::U4) => (4, true),
        Some(SigType::I8) => (8, false),
        Some(SigType::U8) => (8, true),
        _ => return,
    };
    module.mark_enum(asm, type_token);
    module.set_enum_width(asm, type_token, width);
    if unsigned {
        module.set_enum_unsigned(asm, type_token);
    }
    if width == 8 {
        module.set_enum_wide(asm, type_token);
    }
}

/// Whether an enum member's constant names an unsigned underlying type, the enum's: an unsigned
/// integer, a `char` or a `bool` (ECMA-335 6th ed II.14.3 and I.8.2.2).
fn enum_constant_is_unsigned(value: &ConstantValue) -> bool {
    matches!(
        value,
        ConstantValue::U1(_)
            | ConstantValue::U2(_)
            | ConstantValue::U4(_)
            | ConstantValue::U8(_)
            | ConstantValue::Char(_)
            | ConstantValue::Bool(_)
    )
}

/// The underlying byte width an enum constant's kind implies (`sbyte`/`byte`/`bool` = 1,
/// `short`/`ushort`/`char` = 2, `int`/`uint` = 4, `long`/`ulong` = 8) -- the enum's underlying
/// type, which every member shares. `Enum.Format`'s "X" zero-pads to `width * 2` hex digits.
fn enum_constant_width(value: &ConstantValue) -> u8 {
    match value {
        ConstantValue::I1(_) | ConstantValue::U1(_) | ConstantValue::Bool(_) => 1,
        ConstantValue::I2(_) | ConstantValue::U2(_) | ConstantValue::Char(_) => 2,
        ConstantValue::I8(_) | ConstantValue::U8(_) => 8,
        _ => 4,
    }
}

/// An integer constant's value as `i64` (an enum's underlying type is an integer kind).
fn constant_as_i64(value: ConstantValue) -> Option<i64> {
    match value {
        ConstantValue::Char(c) => Some(i64::from(c)),
        ConstantValue::I1(n) => Some(i64::from(n)),
        ConstantValue::U1(n) => Some(i64::from(n)),
        ConstantValue::I2(n) => Some(i64::from(n)),
        ConstantValue::U2(n) => Some(i64::from(n)),
        ConstantValue::I4(n) => Some(i64::from(n)),
        ConstantValue::U4(n) => Some(i64::from(n)),
        ConstantValue::I8(n) => Some(n),
        ConstantValue::U8(n) => Some(n as i64),
        _ => None,
    }
}

/// A signature key (method name + parameter types) for interface / abstract dispatch.
/// The same key is computed for a `callvirt` target and for the implementing method,
/// so they match. Each parameter is encoded portably via [`encode_sig_type`] (resolving a
/// token-bearing `Class` / `ValueType` -- e.g. an enum parameter like `System.IO.SeekOrigin`
/// -- to its qualified name): a program's `callvirt` MemberRef names that type through a
/// `TypeRef` token while the corlib's abstract MethodDef names it through a `TypeDef` token, so
/// the raw `{:?}` of the two `SigType`s would differ and the dispatch would resolve to no method.
/// Resolving to the name makes both sides encode identically (the same fix `name_key` applies to
/// BCL-call resolution). A token-free parameter (a primitive, `string`, `object`, or an
/// array/pointer/byref thereof) keeps its stable short form, so primitive-only signatures encode
/// exactly as before.
fn sig_encode(
    assembly: &Assembly,
    name: &str,
    params: &[SigType],
    generic_arity: u32,
    arguments: &[SigType],
) -> String {
    let mut key = match (generic_arity, arguments.is_empty()) {
        (0, _) => alloc::format!("{name}|"),
        (arity, true) => alloc::format!("{name}`{arity}|"),
        (arity, false) => {
            let mut spelled = alloc::format!("{name}`{arity}<");
            for (index, argument) in arguments.iter().enumerate() {
                if index > 0 {
                    spelled.push(',');
                }
                spelled.push_str(&encode_sig_type(assembly, argument));
            }
            spelled.push_str(">|");
            spelled
        }
    };
    for param in params {
        key.push_str(&encode_sig_type(assembly, param));
        key.push(',');
    }
    key
}

/// [`sig_encode`] for parameters that are already encoded, in order -- for a caller whose
/// parameters cannot be encoded against one assembly (a member of an instantiation, whose declared
/// parameters and substituted type arguments were written in two). The key's format is
/// [`sig_encode`]'s, which builds it from the same parts.
pub(crate) fn sig_encode_encoded(
    assembly: &Assembly,
    name: &str,
    generic_arity: u32,
    encoded_params: &[String],
) -> String {
    let mut key = sig_encode(assembly, name, &[], generic_arity, &[]);
    for param in encoded_params {
        key.push_str(param);
        key.push(',');
    }
    key
}

/// Builds each type's signature-keyed method map (its virtual / interface-implementing
/// methods, including inherited, keyed by [`sig_encode`]), for dispatching `callvirt`
/// to an interface or abstract method on a value of that runtime type.
fn build_sig_methods(
    module: &mut Module,
    assembly: &Assembly,
    _asm: u8,
    type_offset: usize,
    extends: &[Token],
    virtuals: &[Vec<VirtualMethod>],
    nonvirtuals: &[Vec<VirtualMethod>],
    relisted: &[BTreeSet<String>],
) {
    let no_relisting: Vec<BTreeSet<String>> = alloc::vec![BTreeSet::new(); extends.len()];
    let mut virtual_memo: Vec<Option<BTreeMap<String, MethodId>>> =
        alloc::vec![None; extends.len()];
    let mut nonvirtual_memo: Vec<Option<BTreeMap<String, MethodId>>> =
        alloc::vec![None; extends.len()];
    for local in 0..extends.len() {
        let methods =
            compute_sig_methods(assembly, local, extends, virtuals, relisted, &mut virtual_memo);
        if !methods.is_empty() {
            module.set_sig_methods((type_offset + local) as u32, methods);
        }
        let nonvirtual = compute_sig_methods(
            assembly,
            local,
            extends,
            nonvirtuals,
            &no_relisting,
            &mut nonvirtual_memo,
        );
        if !nonvirtual.is_empty() {
            module.set_sig_methods_nonvirtual((type_offset + local) as u32, nonvirtual);
        }
    }
}

/// The memoized signature-keyed method map of `type_id`: its base's map plus its own
/// virtual methods.
///
/// **A derived method's key replaces the inherited one ONLY WHERE THE LANGUAGE SAYS IT DOES**, and
/// that is not "always": every insert goes through [`insert_virtual_dispatch_entry`], which is where
/// ECMA-334 20.4.2's re-listing rule lives for this builder and the two others.
fn compute_sig_methods(
    assembly: &Assembly,
    type_id: usize,
    extends: &[Token],
    virtuals: &[Vec<VirtualMethod>],
    relisted: &[BTreeSet<String>],
    memo: &mut [Option<BTreeMap<String, MethodId>>],
) -> BTreeMap<String, MethodId> {
    if let Some(methods) = &memo[type_id] {
        return methods.clone();
    }
    let mut methods = match base_type_id(extends[type_id], extends.len()) {
        Some(base) => compute_sig_methods(assembly, base, extends, virtuals, relisted, memo),
        None => BTreeMap::new(),
    };
    for method in &virtuals[type_id] {
        let key = sig_encode(assembly, &method.name, &method.params, method.generic_arity, &[]);
        insert_virtual_dispatch_entry(
            &mut methods,
            key,
            method.id,
            method.newslot,
            &relisted[type_id],
        );
    }
    memo[type_id] = Some(methods.clone());
    methods
}

/// Files a derived virtual method into a signature-keyed dispatch map, honoring ECMA-334 20.4.2.
///
/// **A derived method's key replaces the inherited one ONLY WHERE THE LANGUAGE SAYS IT DOES.** A
/// class that hides a base method with `new virtual` WITHOUT re-listing the interface leaves the
/// base's interface mapping in force -- the hiding method is what the STATIC type calls and NOT what
/// the interface reaches. These maps are consulted where the static target has no vtable slot
/// (interface and abstract dispatch: see `resolve_callvirt`), so an unconditional insert hands the
/// interface the hiding method and breaks that rule.
///
///
fn insert_virtual_dispatch_entry(
    methods: &mut BTreeMap<String, MethodId>,
    key: String,
    id: MethodId,
    newslot: bool,
    relisted: &BTreeSet<String>,
) {
    if newslot && methods.contains_key(&key) && !relisted.contains(&key) {
        return;
    }
    methods.insert(key, id);
}

/// For each local type, the signature keys declared by the interfaces THAT TYPE ITSELF lists.
///
/// This is the "re-listed" set ECMA-334 20.4.2 turns on: a type re-implements an interface method
/// only when the type's own `InterfaceImpl` rows name an interface declaring that signature.
/// Inherited interfaces are deliberately NOT included -- inheriting the interface is exactly the
/// case where the base's mapping stays in force.
///
fn relisted_interface_keys(
    assembly: &Assembly,
    type_count: usize,
    type_interfaces: &[Vec<Token>],
) -> Vec<BTreeSet<String>> {
    let mut per_type: Vec<BTreeSet<String>> = alloc::vec![BTreeSet::new(); type_count];
    for (local, tokens) in type_interfaces.iter().enumerate() {
        for token in tokens {
            if token.table() != TYPE_DEF {
                continue;
            }
            let Some(iface) = assembly.type_def(token.row()) else {
                continue;
            };
            for method in iface.methods() {
                let name: String = method.name().unwrap_or("").into();
                let method_sig = method.signature();
                let params: Vec<SigType> = method_sig
                    .as_ref()
                    .map(|sig| sig.parameters.clone())
                    .unwrap_or_default();
                let generic_arity = method_sig.as_ref().map_or(0, |sig| sig.generic_param_count);
                per_type[local].insert(sig_encode(assembly, &name, &params, generic_arity, &[]));
            }
        }
    }
    per_type
}

/// Records each `callvirt` token's target signature key and argument count, so the
/// interpreter can dispatch interface / abstract methods (whose target may resolve to
/// no body). The target name + signature come from the MethodDef table (collected
/// during loading) or a MemberRef; `callvirt` is always on an instance, so the arg
/// count is the parameters plus `this`.
fn bind_call_targets(
    module: &mut Module,
    assembly: &Assembly,
    asm: u8,
    tokens: &BTreeSet<Token>,
    methoddef_sigs: &BTreeMap<u32, (String, Vec<SigType>, u32)>,
) {
    for token in tokens {
        let (key, param_count) = match token.table() {
            METHOD_DEF => match methoddef_sigs.get(&token.row()) {
                Some((name, params, arity)) => (
                    sig_encode(assembly, name, params, *arity, &[]),
                    params.len(),
                ),
                None => continue,
            },
            MEMBER_REF => {
                let Some(member) = assembly.member_ref(token.row()) else {
                    continue;
                };
                let name = member.name().unwrap_or("");
                let signature = member.method_signature();
                let arity = signature.as_ref().map_or(0, |sig| sig.generic_param_count);
                let params = signature.map(|sig| sig.parameters).unwrap_or_default();
                (sig_encode(assembly, name, &params, arity, &[]), params.len())
            }
            _ => continue,
        };
        let arg_count = u16::try_from(param_count + 1).unwrap_or(u16::MAX);
        module.bind_call_target(asm, *token, key, arg_count);
    }
}

/// The interface that declares the method `token`, a row of `assembly`, and the method's name and signature
/// ([`interface_override_signature`]).
#[cfg(feature = "generics")]
fn interface_member_identity(
    module: &Module,
    assembly: &Assembly<'_>,
    asm: u8,
    token: Token,
    type_index: &TypeNameIndex,
) -> Option<(TypeId, String)> {
    let (parent, name, signature) = match token.table() {
        METHOD_DEF => {
            let owner = assembly.method_def_owner(token)?;
            let method = assembly.method(token.row())?;
            (owner.token(), method.name()?, method.signature()?)
        }
        MEMBER_REF => {
            let member = assembly.member_ref(token.row())?;
            (member.parent(), member.name()?, member.method_signature()?)
        }
        _ => return None,
    };
    let type_id = override_type_id(module, assembly, asm, parent, type_index)?;
    Some((type_id, interface_override_signature(assembly, name, &signature)))
}

#[cfg(feature = "generics")]
fn override_type_id(
    module: &Module,
    assembly: &Assembly<'_>,
    asm: u8,
    token: Token,
    type_index: &TypeNameIndex,
) -> Option<TypeId> {
    module.type_id_of(asm, token).or_else(|| {
        type_index_key(assembly, token).and_then(|key| type_index.get(&key).copied())
    })
}

/// A method's name and whole signature, the result first, spelled as [`sig_encode`] spells a key.
#[cfg(feature = "generics")]
fn interface_override_signature(assembly: &Assembly, name: &str, signature: &MethodSig) -> String {
    let mut types = alloc::vec![signature.return_type.clone()];
    types.extend_from_slice(&signature.parameters);
    sig_encode(assembly, name, &types, signature.generic_param_count, &[])
}

/// What a `MemberRef` row MEANS -- its parent, name and signature -- as a comparable key, so two
/// rows denoting one member group together however the table spelled them.
///
/// The parent contributes its `TypeSpec` SIGNATURE where it has one and its qualified NAME
/// otherwise: a constructed interface has no name to compare and two `TypeSpec` rows carrying the
/// same instantiation must still group.
fn member_ref_row_identity(assembly: &Assembly, member: &lamella_metadata::MemberRef<'_>) -> Option<String> {
    let parent = member.parent();
    let parent_key = if parent.table() == TYPE_SPEC {
        alloc::format!("{:?}", assembly.type_spec_signature(parent)?)
    } else {
        let (namespace, name) = assembly.type_token_full_name(parent)?;
        type_key(&namespace, &name)
    };
    let name = member.name()?;
    let signature = member.method_signature();
    let arity = signature.as_ref().map_or(0, |sig| sig.generic_param_count);
    let params = signature.map(|sig| sig.parameters).unwrap_or_default();
    Some(alloc::format!(
        "{parent_key}|{}",
        sig_encode(assembly, name, &params, arity, &[])
    ))
}

/// The identity [`member_ref_row_identity`] spells for a row that names this `MethodDef`: its
/// declaring type's qualified name, its own name and its signature. So a member declared by
/// `MethodDef` in one assembly groups with every `MemberRef` that names it from another, which is how
/// a program's call through `System.Collections.IEnumerable` and the corlib's own reach one member.
fn method_def_identity(assembly: &Assembly, method: Token) -> Option<String> {
    if method.table() != METHOD_DEF {
        return None;
    }
    let declaring = assembly
        .type_defs()
        .position(|type_def| type_def.methods().any(|candidate| candidate.rid() == method.row()))?;
    let declaring = Token::new(TYPE_DEF, u32::try_from(declaring + 1).ok()?);
    method_identity_on(assembly, declaring, method)
}

/// [`method_def_identity`] for a caller that already holds the declaring `TypeDef` token.
fn method_identity_on(assembly: &Assembly, declaring: Token, method: Token) -> Option<String> {
    let (namespace, type_name) = assembly.type_token_full_name(declaring)?;
    let definition = assembly.method(method.row())?;
    let name = definition.name()?;
    let signature = definition.signature();
    let arity = signature.as_ref().map_or(0, |sig| sig.generic_param_count);
    let params = signature.map(|sig| sig.parameters).unwrap_or_default();
    Some(alloc::format!(
        "{}|{}",
        type_key(&namespace, &type_name),
        sig_encode(assembly, name, &params, arity, &[])
    ))
}

/// How a type's base resolves for vtable construction: a same-assembly base (a local index
/// into this load's `extends`/`virtuals`, recursed through `memo`), a cross-assembly base
/// already loaded (its vtable slots inherited directly), or no base.
enum BaseVtable {
    /// A same-assembly base at this local index -- its vtable is computed in this same pass.
    Local(usize),
    /// A previously loaded (cross-assembly) base's vtable slots, to seed this type's table so
    /// its layout is inherited and this type's own newslot virtuals append after it.
    Extern(Vec<VtableSlot>),
    /// No (or an unresolvable) base: the table starts empty.
    None,
}

/// Builds each type's virtual method table and records each virtual method's slot,
/// following single inheritance (II.12.2): a type's table extends its base's, a
/// `newslot` method appends a slot, and an override (matched by signature key) replaces the
/// inherited slot. A base reached by a cross-assembly `TypeRef` (e.g. a corlib type extending
/// a previously loaded `[mscorlib]System.Object`, or a program class extending a corlib class)
/// has its already-built vtable layout inherited, so the derived type's own virtuals start
/// AFTER the base's slots (Object's Equals=0 / GetHashCode=1 / ToString=2). (Abstract /
/// interface dispatch goes through the signature-keyed map instead; see [`build_sig_methods`].)
fn build_vtables(
    module: &mut Module,
    assembly: &Assembly,
    type_offset: usize,
    type_index: &TypeNameIndex,
    extends: &[Token],
    virtuals: &[Vec<VirtualMethod>],
) {
    let bases: Vec<BaseVtable> = (0..extends.len())
        .map(|local| resolve_base_vtable(module, assembly, type_offset, type_index, extends, local))
        .collect();
    let mut memo: Vec<Option<Vec<VtableSlot>>> = alloc::vec![None; extends.len()];
    let mut visiting: Vec<bool> = alloc::vec![false; extends.len()];
    let mut method_slots: BTreeMap<MethodId, u32> = BTreeMap::new();
    for local in 0..extends.len() {
        let table = compute_vtable(assembly, local, &bases, virtuals, &mut memo, &mut visiting, &mut method_slots);
        let type_id = (type_offset + local) as u32;
        module.set_vtable_slot_keys(
            type_id,
            table
                .iter()
                .map(|slot| (slot.key.clone(), slot.method))
                .collect(),
        );
        if !table.is_empty() {
            module.set_vtable(type_id, table.iter().map(|slot| slot.method).collect());
        }
    }
    for (method, slot) in method_slots {
        module.bind_method_slot(method, slot);
    }
}

/// Resolves type `local`'s base for vtable seeding (see [`BaseVtable`]). A same-assembly
/// `TypeDef` base is a local index. A `TypeRef` base resolves by qualified name through
/// `type_index` (the same cross-assembly resolution interfaces / `castclass` use): if it lands
/// inside this load's own type range it is a local index (a same-assembly base encoded as a
/// TypeRef), otherwise it is a previously loaded type whose stored vtable slots seed this one.
fn resolve_base_vtable(
    module: &Module,
    assembly: &Assembly,
    type_offset: usize,
    type_index: &TypeNameIndex,
    extends: &[Token],
    local: usize,
) -> BaseVtable {
    if let Some(base) = base_type_id(extends[local], extends.len()) {
        return BaseVtable::Local(base);
    }
    let extends_token = extends[local];
    if extends_token.table() != TYPE_REF {
        return BaseVtable::None;
    }
    let Some(global) =
        type_index_key(assembly, extends_token).and_then(|key| type_index.get(&key).copied())
    else {
        return BaseVtable::None;
    };
    let local_count = extends.len();
    if let Some(base_local) = (global as usize)
        .checked_sub(type_offset)
        .filter(|&i| i < local_count && i != local)
    {
        return BaseVtable::Local(base_local);
    }
    match module.vtable_slot_keys(global) {
        Some(slots) => BaseVtable::Extern(
            slots
                .iter()
                .map(|(key, method)| VtableSlot {
                    key: key.clone(),
                    method: *method,
                })
                .collect(),
        ),
        None => BaseVtable::None,
    }
}

/// The memoized vtable of `type_id`, seeding from the base type (a same-assembly base recursed
/// here, a cross-assembly base's stored slots inherited) so a derived table extends its base's.
/// Records each of this type's own virtual methods' slots.
fn compute_vtable(
    assembly: &Assembly,
    type_id: usize,
    bases: &[BaseVtable],
    virtuals: &[Vec<VirtualMethod>],
    memo: &mut [Option<Vec<VtableSlot>>],
    visiting: &mut [bool],
    method_slots: &mut BTreeMap<MethodId, u32>,
) -> Vec<VtableSlot> {
    if let Some(table) = &memo[type_id] {
        return table.clone();
    }
    if visiting[type_id] {
        return Vec::new();
    }
    visiting[type_id] = true;
    let mut table = match &bases[type_id] {
        BaseVtable::Local(base) => {
            compute_vtable(assembly, *base, bases, virtuals, memo, visiting, method_slots)
        }
        BaseVtable::Extern(slots) => slots.clone(),
        BaseVtable::None => Vec::new(),
    };
    for method in &virtuals[type_id] {
        let key = sig_encode(assembly, &method.name, &method.params, method.generic_arity, &[]);
        let overridden = (!method.newslot)
            .then(|| lamella_metadata::overridden_slot(&table, |slot| slot.key == key))
            .flatten();
        let slot = match overridden {
            Some(slot) => {
                table[slot].method = method.id;
                slot as u32
            }
            None => {
                table.push(VtableSlot {
                    key,
                    method: method.id,
                });
                (table.len() - 1) as u32
            }
        };
        method_slots.insert(method.id, slot);
    }
    visiting[type_id] = false;
    memo[type_id] = Some(table.clone());
    table
}

/// The base type's id from an `extends` token: a same-assembly `TypeDef` in range
/// (its 1-based row is the type id + 1), or `None` for `System.Object` / an external
/// base (a `TypeRef`) or a nil token.
fn base_type_id(extends: Token, count: usize) -> Option<usize> {
    if extends.table() != TYPE_DEF {
        return None;
    }
    let index = (extends.row() as usize).checked_sub(1)?;
    (index < count).then_some(index)
}

/// Binds each type's `TypeDef` token to its id and records its base and value-type-ness, so
/// `castclass` / `isinst` can resolve a target type and test the subtype relation at run
/// time, and a `callvirt` to a value type's own method on a box can auto-unbox `this`.
fn bind_types(
    assembly: &Assembly,
    module: &mut Module,
    asm: u8,
    type_offset: usize,
    extends: &[Token],
    is_value_type: &[bool],
    type_index: &TypeNameIndex,
) {
    for local in 0..extends.len() {
        let token = Token::new(TYPE_DEF, (local + 1) as u32);
        let type_id = (type_offset + local) as u32;
        module.bind_type_token(asm, token, type_id);
        let base = base_type_id(extends[local], extends.len())
            .map(|base| (type_offset + base) as u32)
            .or_else(|| external_base_type_id(assembly, extends[local], type_index));
        module.set_type_base(type_id, base);
        module.set_type_is_value_type(type_id, is_value_type[local]);
    }
}

/// The id of a base type declared in ANOTHER assembly, resolved by name through the shared
/// type index.
///
/// [`base_type_id`] answers only for a `TypeDef` -- a base in the same assembly -- and returned
/// `None` for everything else, so a type extending one from another assembly was recorded with NO
/// BASE AT ALL. The base chain is what `castclass` / `isinst` and the `stelem.ref` covariance check
/// walk, so the subtype relation simply stopped at every assembly boundary: a covariant store of a
/// program's driver into a library-typed array was refused, and a library delegate could not be
/// recognized as one because its base (`System.MulticastDelegate`) is a `TypeRef` into corlib.
/// Virtual dispatch never noticed, because it goes through the vtable and never walks the chain --
/// which is why overrides across the boundary always worked and hid this.
///
/// Resolution is by NAME, the same lookup the delegate `Invoke` arm uses. Libraries are loaded
/// before the assemblies that reference them, so the base is already in the index by the time
/// anything refers to it.
fn external_base_type_id(
    assembly: &Assembly,
    extends: Token,
    type_index: &TypeNameIndex,
) -> Option<TypeId> {
    if extends.table() != TYPE_REF {
        return None;
    }
    type_index.get(&type_index_key(assembly, extends)?).copied()
}

/// The `TypeDef` rows of `assembly` that declare type parameters -- its open generic definitions.
///
/// Built from the `GenericParam` OWNER TAG rather than from `type_parameter_names`, which is the
/// obvious accessor and is keyed on rows that have a NAME. A parameter with no name is dropped
/// there, so a type whose parameters are all unnamed would read as non-generic -- rare from csc and
/// perfectly legal in the file format. TypeOrMethodDef (II.24.2.6) is one tag bit with TypeDef = 0,
/// so an EVEN code is a type's parameter and the row is `code >> 1`.
pub(crate) fn generic_definition_rows(assembly: &Assembly) -> BTreeSet<u32> {
    assembly
        .generic_params()
        .filter(|&(_, _, owner, _)| owner & 1 == 0)
        .map(|(_, _, owner, _)| owner >> 1)
        .collect()
}

/// Resolves each type's implemented-interface tokens to global [`TypeId`]s and records them
/// on the module, so `castclass` / `isinst` to an interface can test the implements relation.
///
/// An interface token is a `TypeDefOrRef`: a same-assembly `TypeDef` resolves directly through
/// the module's token map; a `TypeRef` (a cross-assembly interface such as a program class's
/// `[corlib]System.IComparable`, or a same-assembly forward reference) resolves by qualified name
/// through `type_index`. A `TypeSpec` -- a constructed generic interface such as `IEquatable<E>` --
/// names an instantiation, and no instantiation exists yet when this runs, so it is left for the
/// monomorphizer, which appends it to the same list once the instantiation set has been emitted.
fn bind_interfaces(
    module: &mut Module,
    assembly: &Assembly,
    asm: u8,
    type_offset: usize,
    type_index: &TypeNameIndex,
    type_interfaces: &[Vec<Token>],
) {
    for (local, interface_tokens) in type_interfaces.iter().enumerate() {
        let mut resolved = Vec::new();
        for token in interface_tokens {
            let interface_id = module.type_id_of(asm, *token).or_else(|| {
                type_index_key(assembly, *token).and_then(|key| type_index.get(&key).copied())
            });
            if let Some(interface_id) = interface_id {
                resolved.push(interface_id);
            }
        }
        if !resolved.is_empty() {
            module.set_type_interfaces((type_offset + local) as TypeId, resolved);
        }
    }
}

/// The parameter types of a signature (empty if absent).
fn parameters_of(signature: Option<&MethodSig>) -> &[SigType] {
    match signature {
        Some(method_sig) => &method_sig.parameters,
        None => &[],
    }
}

/// Picks the `Console.WriteLine` overload by its parameter type.
fn console_write_line_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
    let intrinsic: (IntrinsicFn, u32) = match parameters_of(signature) {
        [] => intrinsic!(console_write_line_empty),
        [SigType::String] => intrinsic!(console_write_line),
        [SigType::I4] => intrinsic!(console_write_line_int32),
        [SigType::I8] => intrinsic!(console_write_line_int64),
        [SigType::U4] => intrinsic!(console_write_line_uint32),
        [SigType::U8] => intrinsic!(console_write_line_uint64),
        [SigType::Boolean] => intrinsic!(console_write_line_bool),
        [SigType::Char] => intrinsic!(console_write_line_char),
        #[cfg(feature = "float")]
        [SigType::R8] => intrinsic!(console_write_line_double),
        #[cfg(feature = "float")]
        [SigType::R4] => intrinsic!(console_write_line_single),
        [SigType::Object] => intrinsic!(console_write_line_object),
        _ => return None,
    };
    Some(intrinsic)
}

/// A two-`Decimal` operator/comparison: both parameters are the `Decimal` value type (each
/// arriving as the inline value-type struct). Binds only that two-operand form.
fn decimal_binary_op(
    intrinsic: (IntrinsicFn, u32),
    signature: Option<&MethodSig>,
) -> Option<(IntrinsicFn, u32)> {
    match parameters_of(signature) {
        [SigType::ValueType(_), SigType::ValueType(_)] => Some(intrinsic),
        _ => None,
    }
}

/// The parameterless `ToString()` overload binds to `intrinsic`; the formatting
/// overloads (`ToString(string)` / `ToString(IFormatProvider)`) are not modeled.
fn to_string_overload(
    intrinsic: (IntrinsicFn, u32),
    signature: Option<&MethodSig>,
) -> Option<(IntrinsicFn, u32)> {
    match parameters_of(signature) {
        [] => Some(intrinsic),
        _ => None,
    }
}

/// Picks the `Console.Write` overload (no line terminator) by its parameter type.
fn console_write_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
    let intrinsic: (IntrinsicFn, u32) = match parameters_of(signature) {
        [SigType::String] => intrinsic!(console_write),
        [SigType::I4] => intrinsic!(console_write_int32),
        [SigType::I8] => intrinsic!(console_write_int64),
        [SigType::U4] => intrinsic!(console_write_uint32),
        [SigType::U8] => intrinsic!(console_write_uint64),
        [SigType::Boolean] => intrinsic!(console_write_bool),
        [SigType::Char] => intrinsic!(console_write_char),
        #[cfg(feature = "float")]
        [SigType::R8] => intrinsic!(console_write_double),
        #[cfg(feature = "float")]
        [SigType::R4] => intrinsic!(console_write_single),
        _ => return None,
    };
    Some(intrinsic)
}

/// Picks the `String.Concat` overload by its parameter types: two or three strings (what `a + b`
/// on strings emits) or two or three objects. Any other overload returns `None`.
fn string_concat_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
    match parameters_of(signature) {
        [SigType::String, SigType::String] => Some(intrinsic!(string_concat)),
        [SigType::String, SigType::String, SigType::String] => Some(intrinsic!(string_concat3)),
        [SigType::Object, SigType::Object] => Some(intrinsic!(string_concat_object2)),
        [SigType::Object, SigType::Object, SigType::Object] => Some(intrinsic!(string_concat_object3)),
        _ => None,
    }
}

/// The `String.Length` getter -- an instance method with no explicit parameters.
fn string_get_length_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
    match parameters_of(signature) {
        [] => Some(intrinsic!(string_get_length)),
        _ => None,
    }
}

/// The `String.op_Equality(string, string)` operator (what `==` on strings emits).
fn string_equals_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
    match parameters_of(signature) {
        [SigType::String, SigType::String] => Some(intrinsic!(string_equals)),
        _ => None,
    }
}

/// The `String.op_Inequality(string, string)` operator (`!=`).
fn string_not_equals_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
    match parameters_of(signature) {
        [SigType::String, SigType::String] => Some(intrinsic!(string_not_equals)),
        _ => None,
    }
}

/// `String.IsNullOrEmpty(string)` -- a static one-string predicate.
fn string_is_null_or_empty_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
    match parameters_of(signature) {
        [SigType::String] => Some(intrinsic!(string_is_null_or_empty)),
        _ => None,
    }
}

/// `String.Substring(int)` / `Substring(int, int)` -- instance methods.
fn string_substring_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
    match parameters_of(signature) {
        [SigType::I4] => Some(intrinsic!(string_substring)),
        [SigType::I4, SigType::I4] => Some(intrinsic!(string_substring_len)),
        _ => None,
    }
}

/// The `String.get_Chars(int)` indexer (`s[i]`) -- an instance method taking an
/// `int` index.
fn string_get_chars_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
    match parameters_of(signature) {
        [SigType::I4] => Some(intrinsic!(string_get_chars)),
        _ => None,
    }
}

/// The `String(char*)` / `String(char*, int, int)` constructors. The bound intrinsics are
/// identity anchors: the interpreter's `newobj` routes both through its frames-aware
/// string materialization (the char* may point into a caller frame's stackalloc buffer),
/// so binding here is what makes the constructor token resolve.
fn string_ctor_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
    match parameters_of(signature) {
        [SigType::Pointer(value)] if **value == SigType::Char => {
            Some(intrinsic!(string_ctor_char_ptr))
        }
        [SigType::Pointer(value), SigType::I4, SigType::I4] if **value == SigType::Char => {
            Some(intrinsic!(string_ctor_char_ptr_range))
        }
        [SigType::SzArray(element)] if **element == SigType::Char => {
            Some(intrinsic!(string_ctor_char_array))
        }
        [SigType::SzArray(element), SigType::I4, SigType::I4] if **element == SigType::Char => {
            Some(intrinsic!(string_ctor_char_array_range))
        }
        [SigType::Char, SigType::I4] => Some(intrinsic!(string_ctor_char_repeat)),
        _ => None,
    }
}

/// The NETMFv4_4-profile BCL bindings beyond the Kernel Profile, gated by
/// `NETMFv4_4`: the overload pickers plus the `extended_intrinsic` dispatch `bcl_intrinsic`
/// delegates to.
#[cfg(any(
    feature = "NETMFv4_4",
    feature = "text",
    feature = "collections",
    feature = "float"
))]
mod extended {
    use super::*;

    #[cfg(feature = "text")]
    /// `String.IndexOf(char)` / `IndexOf(string)` -- the ordinal-search overloads.
    fn string_index_of_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::Char] => Some(intrinsic!(string_index_of_char)),
            [SigType::String] => Some(intrinsic!(string_index_of_string)),
            _ => None,
        }
    }

    #[cfg(feature = "text")]
    /// `String.LastIndexOf(char)`.
    fn string_last_index_of_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::Char] => Some(intrinsic!(string_last_index_of_char)),
            _ => None,
        }
    }

    #[cfg(feature = "text")]
    /// A one-string-argument predicate (`StartsWith` / `EndsWith` / `Contains`), ordinal.
    fn string_one_string_predicate(
        intrinsic: (IntrinsicFn, u32),
        signature: Option<&MethodSig>,
    ) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::String] => Some(intrinsic),
            _ => None,
        }
    }

    #[cfg(feature = "text")]
    /// A parameterless string-returning transform (`ToUpper` / `ToLower` / `Trim`); the
    /// culture/char-set overloads are not modeled.
    fn string_no_arg_transform(
        intrinsic: (IntrinsicFn, u32),
        signature: Option<&MethodSig>,
    ) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [] => Some(intrinsic),
            _ => None,
        }
    }

    #[cfg(feature = "text")]
    /// `String.Replace(char, char)` / `Replace(string, string)`.
    fn string_replace_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::Char, SigType::Char] => Some(intrinsic!(string_replace_char)),
            [SigType::String, SigType::String] => Some(intrinsic!(string_replace_string)),
            _ => None,
        }
    }

#[cfg(any(feature = "NETMFv4_4", feature = "float"))]
    /// `Math.Abs` over `int`, `long` or `double` -- whichever of the three this build carries.
    fn math_abs_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::I4] => MATH_ABS_I32,
            [SigType::I8] => MATH_ABS_I64,
            [SigType::R8] => MATH_ABS_F64,
            _ => None,
        }
    }

    /// A unary `double -> double` `Math` overload (`Floor` / `Ceiling` / `Truncate` / `Round`).
    #[cfg(feature = "float")]
    fn math_unary_f64_overload(
        intrinsic: (IntrinsicFn, u32),
        signature: Option<&MethodSig>,
    ) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::R8] => Some(intrinsic),
            _ => None,
        }
    }

#[cfg(any(feature = "NETMFv4_4", feature = "float"))]
    /// A binary `Math` overload (`Max` / `Min`) over two ints, two longs or two doubles.
    fn math_binary_overload(
        int32: Option<(IntrinsicFn, u32)>,
        int64: Option<(IntrinsicFn, u32)>,
        float: Option<(IntrinsicFn, u32)>,
        signature: Option<&MethodSig>,
    ) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::I4, SigType::I4] => int32,
            [SigType::I8, SigType::I8] => int64,
            [SigType::R8, SigType::R8] => float,
            _ => None,
        }
    }

    #[cfg(feature = "NETMFv4_4")]
    const MATH_ABS_I32: Option<(IntrinsicFn, u32)> = Some(intrinsic!(math_abs_int32));
    #[cfg(not(feature = "NETMFv4_4"))]
    const MATH_ABS_I32: Option<(IntrinsicFn, u32)> = None;
    #[cfg(feature = "NETMFv4_4")]
    const MATH_ABS_I64: Option<(IntrinsicFn, u32)> = Some(intrinsic!(math_abs_int64));
    #[cfg(not(feature = "NETMFv4_4"))]
    const MATH_ABS_I64: Option<(IntrinsicFn, u32)> = None;
    #[cfg(feature = "float")]
    const MATH_ABS_F64: Option<(IntrinsicFn, u32)> = Some(intrinsic!(math_abs_f64));
    #[cfg(not(feature = "float"))]
    const MATH_ABS_F64: Option<(IntrinsicFn, u32)> = None;
    #[cfg(feature = "NETMFv4_4")]
    const MATH_MAX_I32: Option<(IntrinsicFn, u32)> = Some(intrinsic!(math_max_int32));
    #[cfg(not(feature = "NETMFv4_4"))]
    const MATH_MAX_I32: Option<(IntrinsicFn, u32)> = None;
    #[cfg(feature = "NETMFv4_4")]
    const MATH_MAX_I64: Option<(IntrinsicFn, u32)> = Some(intrinsic!(math_max_int64));
    #[cfg(not(feature = "NETMFv4_4"))]
    const MATH_MAX_I64: Option<(IntrinsicFn, u32)> = None;
    #[cfg(feature = "NETMFv4_4")]
    const MATH_MIN_I32: Option<(IntrinsicFn, u32)> = Some(intrinsic!(math_min_int32));
    #[cfg(not(feature = "NETMFv4_4"))]
    const MATH_MIN_I32: Option<(IntrinsicFn, u32)> = None;
    #[cfg(feature = "NETMFv4_4")]
    const MATH_MIN_I64: Option<(IntrinsicFn, u32)> = Some(intrinsic!(math_min_int64));
    #[cfg(not(feature = "NETMFv4_4"))]
    const MATH_MIN_I64: Option<(IntrinsicFn, u32)> = None;

    /// The double `Math.Max` / `Math.Min` intrinsics, present exactly with `float` -- the capability
    /// the declaration is gated on, which is what makes presence and function agree.
    #[cfg(feature = "float")]
    const MATH_MAX_F64: Option<(IntrinsicFn, u32)> = Some(intrinsic!(math_max_f64));
    #[cfg(not(feature = "float"))]
    const MATH_MAX_F64: Option<(IntrinsicFn, u32)> = None;
    #[cfg(feature = "float")]
    const MATH_MIN_F64: Option<(IntrinsicFn, u32)> = Some(intrinsic!(math_min_f64));
    #[cfg(not(feature = "float"))]
    const MATH_MIN_F64: Option<(IntrinsicFn, u32)> = None;

    #[cfg(feature = "NETMFv4_4")]
    /// `Math.Sign(int)` / `Sign(long)` -- both return an `int`.
    ///
    /// There is deliberately no `R8` arm: `Math.Sign(double)` throws `ArithmeticException` on NaN,
    /// and an intrinsic cannot name an exception type -- so the corlib carries a managed body for
    /// it instead, and both tiers run that one body.
    fn math_sign_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::I4] => Some(intrinsic!(math_sign_int32)),
            [SigType::I8] => Some(intrinsic!(math_sign_int64)),
            _ => None,
        }
    }

    #[cfg(feature = "text")]
    /// A one-`char` `System.Char` method (classification or ASCII casing).
    fn char_one_arg_overload(
        intrinsic: (IntrinsicFn, u32),
        signature: Option<&MethodSig>,
    ) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::Char] => Some(intrinsic),
            _ => None,
        }
    }

    #[cfg(feature = "text")]
    /// A single-`string`-argument static method (`Int32.Parse`, `Boolean.Parse`, ...). The
    /// format-provider / number-styles overloads are not modeled.
    fn one_string_overload(
        intrinsic: (IntrinsicFn, u32),
        signature: Option<&MethodSig>,
    ) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::String] => Some(intrinsic),
            _ => None,
        }
    }

    #[cfg(feature = "NETMFv4_4")]
    /// `System.Convert.ToString(value)`: dispatch to the primitive's `ToString` rendering by
    /// the argument type (each is a Kernel/base intrinsic reused for the static conversion).
    fn convert_to_string_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::I4] => Some(intrinsic!(int32_to_string)),
            [SigType::I8] => Some(intrinsic!(int64_to_string)),
            [SigType::Boolean] => Some(intrinsic!(boolean_to_string)),
            #[cfg(feature = "float")]
            [SigType::R8] => Some(intrinsic!(double_to_string)),
            #[cfg(feature = "float")]
            [SigType::R4] => Some(intrinsic!(single_to_string)),
            [SigType::Char] => Some(intrinsic!(char_to_string)),
            _ => None,
        }
    }

    #[cfg(feature = "text")]
    /// `String.PadLeft(int)` / `PadLeft(int, char)` (and the `PadRight` pair).
    fn string_pad_overload(
        intrinsic: (IntrinsicFn, u32),
        signature: Option<&MethodSig>,
    ) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::I4] | [SigType::I4, SigType::Char] => Some(intrinsic),
            _ => None,
        }
    }

    #[cfg(feature = "text")]
    /// `String.Insert(int, string)`.
    fn string_insert_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::I4, SigType::String] => Some(intrinsic!(string_insert)),
            _ => None,
        }
    }

    #[cfg(feature = "text")]
    /// `String.Remove(int)` / `Remove(int, int)`.
    fn string_remove_overload(signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
        match parameters_of(signature) {
            [SigType::I4] | [SigType::I4, SigType::I4] => Some(intrinsic!(string_remove)),
            _ => None,
        }
    }

    /// `System.Text` intrinsic hook. `System.Text.StringBuilder` is now ordinary managed C# over a
    /// `char[] _chars` buffer -- materialized through the one `String.CreateFromChars` seam -- so no
    /// StringBuilder instance method binds to an intrinsic here (the `Encoding` family is managed
    /// too). Kept as the `System.Text` dispatch hook (`bcl_intrinsic` routes the namespace here).
    pub(super) fn text_intrinsic(
        _type_name: &str,
        _method: &str,
        _signature: Option<&MethodSig>,
    ) -> Option<(IntrinsicFn, u32)> {
        None
    }

    #[cfg(feature = "collections")]
    /// The `get_Count` / `Contains` / `Clear` methods shared by `Stack` and `Queue` (both
    /// are array-backed, so they reuse the list intrinsics).
    fn collection_shared(method: &str, signature: Option<&MethodSig>) -> Option<(IntrinsicFn, u32)> {
        match (method, parameters_of(signature)) {
            ("get_Count", []) => Some(intrinsic!(list_get_count)),
            ("Contains", [SigType::Object]) => Some(intrinsic!(collection_contains)),
            ("Clear", []) => Some(intrinsic!(list_clear)),
            _ => None,
        }
    }

    /// `System.Collections` instance methods (NMF v4.4): ArrayList, Hashtable, Stack, Queue.
    /// Each `.ctor` is handled at `newobj` (see `list_ctor`); these are the instance calls
    /// (an `Item` indexer is `get_Item` / `set_Item`).
    pub(super) fn collections_intrinsic(
        type_name: &str,
        method: &str,
        signature: Option<&MethodSig>,
    ) -> Option<(IntrinsicFn, u32)> {
        match (type_name, method) {
            #[cfg(feature = "collections")]
            ("ArrayList", "Add") => match parameters_of(signature) {
                [SigType::Object] => Some(intrinsic!(list_add)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("ArrayList", "get_Item") => match parameters_of(signature) {
                [SigType::I4] => Some(intrinsic!(list_get_item)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("ArrayList", "set_Item") => match parameters_of(signature) {
                [SigType::I4, SigType::Object] => Some(intrinsic!(list_set_item)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("ArrayList", "get_Count") => match parameters_of(signature) {
                [] => Some(intrinsic!(list_get_count)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("ArrayList", "Clear") => match parameters_of(signature) {
                [] => Some(intrinsic!(list_clear)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("ArrayList", "RemoveAt") => match parameters_of(signature) {
                [SigType::I4] => Some(intrinsic!(list_remove_at)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("ArrayList", "Insert") => match parameters_of(signature) {
                [SigType::I4, SigType::Object] => Some(intrinsic!(list_insert)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Hashtable", "Add") => match parameters_of(signature) {
                [SigType::Object, SigType::Object] => Some(intrinsic!(map_add)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Hashtable", "get_Item") => match parameters_of(signature) {
                [SigType::Object] => Some(intrinsic!(map_get_item)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Hashtable", "set_Item") => match parameters_of(signature) {
                [SigType::Object, SigType::Object] => Some(intrinsic!(map_set_item)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Hashtable", "get_Count") => match parameters_of(signature) {
                [] => Some(intrinsic!(map_get_count)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Hashtable", "Contains" | "ContainsKey") => match parameters_of(signature) {
                [SigType::Object] => Some(intrinsic!(map_contains)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Hashtable", "Remove") => match parameters_of(signature) {
                [SigType::Object] => Some(intrinsic!(map_remove)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Hashtable", "Clear") => match parameters_of(signature) {
                [] => Some(intrinsic!(list_clear)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Stack", "Push") => match parameters_of(signature) {
                [SigType::Object] => Some(intrinsic!(collection_push)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Stack", "Pop") => match parameters_of(signature) {
                [] => Some(intrinsic!(stack_pop)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Stack", "Peek") => match parameters_of(signature) {
                [] => Some(intrinsic!(stack_peek)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Queue", "Enqueue") => match parameters_of(signature) {
                [SigType::Object] => Some(intrinsic!(collection_push)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Queue", "Dequeue") => match parameters_of(signature) {
                [] => Some(intrinsic!(queue_dequeue)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Queue", "Peek") => match parameters_of(signature) {
                [] => Some(intrinsic!(queue_peek)),
                _ => None,
            },
            #[cfg(feature = "collections")]
            ("Stack" | "Queue", "get_Count" | "Contains" | "Clear") => {
                collection_shared(method, signature)
            }
            _ => None,
        }
    }

    /// Resolves a NETMFv4_4-profile BCL member (beyond the Kernel set) to its intrinsic. Reached
    /// from `bcl_intrinsic` when the Kernel set has no match.
    pub(super) fn extended_intrinsic(
        type_name: &str,
        method: &str,
        signature: Option<&MethodSig>,
    ) -> Option<(IntrinsicFn, u32)> {
        match (type_name, method) {
            #[cfg(feature = "text")]
            ("String", "IndexOf") => string_index_of_overload(signature),
            #[cfg(feature = "text")]
            ("String", "LastIndexOf") => string_last_index_of_overload(signature),
            #[cfg(feature = "text")]
            ("String", "StartsWith") => string_one_string_predicate(intrinsic!(string_starts_with), signature),
            #[cfg(feature = "text")]
            ("String", "EndsWith") => string_one_string_predicate(intrinsic!(string_ends_with), signature),
            #[cfg(feature = "text")]
            ("String", "Contains") => string_one_string_predicate(intrinsic!(string_contains), signature),
            #[cfg(feature = "text")]
            ("String", "ToUpper") => string_no_arg_transform(intrinsic!(string_to_upper), signature),
            #[cfg(feature = "text")]
            ("String", "ToLower") => string_no_arg_transform(intrinsic!(string_to_lower), signature),
            #[cfg(feature = "text")]
            ("String", "Trim") => string_no_arg_transform(intrinsic!(string_trim), signature),
            #[cfg(feature = "text")]
            ("String", "Replace") => string_replace_overload(signature),
            #[cfg(feature = "text")]
            ("String", "PadLeft") => string_pad_overload(intrinsic!(string_pad_left), signature),
            #[cfg(feature = "text")]
            ("String", "PadRight") => string_pad_overload(intrinsic!(string_pad_right), signature),
            #[cfg(feature = "text")]
            ("String", "Insert") => string_insert_overload(signature),
            #[cfg(feature = "text")]
            ("String", "Remove") => string_remove_overload(signature),
            #[cfg(feature = "text")]
            ("String", "ToCharArray") => string_no_arg_transform(intrinsic!(string_to_char_array), signature),
            #[cfg(feature = "text")]
            ("String", "Equals") => string_one_string_predicate(intrinsic!(string_equals), signature),
            #[cfg(feature = "text")]
            ("String", "Split") => match parameters_of(signature) {
                [SigType::Char, SigType::ValueType(_)] => Some(intrinsic!(string_split_char)),
                _ => None,
            },
            #[cfg(feature = "text")]
            ("String", "Join") => match parameters_of(signature) {
                [SigType::String, SigType::SzArray(element)]
                    if matches!(element.as_ref(), SigType::String) =>
                {
                    Some(intrinsic!(string_join))
                }
                _ => None,
            },
            #[cfg(any(feature = "NETMFv4_4", feature = "float"))]
            ("Math", "Abs") => math_abs_overload(signature),
            #[cfg(any(feature = "NETMFv4_4", feature = "float"))]
            ("Math", "Max") => {
                math_binary_overload(MATH_MAX_I32, MATH_MAX_I64, MATH_MAX_F64, signature)
            }
            #[cfg(any(feature = "NETMFv4_4", feature = "float"))]
            ("Math", "Min") => {
                math_binary_overload(MATH_MIN_I32, MATH_MIN_I64, MATH_MIN_F64, signature)
            }
            #[cfg(feature = "NETMFv4_4")]
            ("Math", "Sign") => math_sign_overload(signature),
            #[cfg(feature = "float")]
            ("Math", "Floor") => math_unary_f64_overload(intrinsic!(math_floor_f64), signature),
            #[cfg(feature = "float")]
            ("Math", "Ceiling") => math_unary_f64_overload(intrinsic!(math_ceiling_f64), signature),
            #[cfg(feature = "float")]
            ("Math", "Truncate") => math_unary_f64_overload(intrinsic!(math_truncate_f64), signature),
            #[cfg(feature = "float")]
            ("Math", "Round") => math_unary_f64_overload(intrinsic!(math_round_f64), signature),
            #[cfg(feature = "math-transcendental")]
            ("Math", "Sqrt") => math_unary_f64_overload(intrinsic!(math_sqrt_f64), signature),
            #[cfg(feature = "math-transcendental")]
            ("Math", "Sin") => math_unary_f64_overload(intrinsic!(math_sin_f64), signature),
            #[cfg(feature = "math-transcendental")]
            ("Math", "Cos") => math_unary_f64_overload(intrinsic!(math_cos_f64), signature),
            #[cfg(feature = "math-transcendental")]
            ("Math", "Tan") => math_unary_f64_overload(intrinsic!(math_tan_f64), signature),
            #[cfg(feature = "math-transcendental")]
            ("Math", "Log") => match parameters_of(signature) {
                [SigType::R8] => Some(intrinsic!(math_log_f64)),
                [SigType::R8, SigType::R8] => Some(intrinsic!(math_log_base_f64)),
                _ => None,
            },
            #[cfg(feature = "math-transcendental")]
            ("Math", "Log10") => math_unary_f64_overload(intrinsic!(math_log10_f64), signature),
            #[cfg(feature = "math-transcendental")]
            ("Math", "Exp") => math_unary_f64_overload(intrinsic!(math_exp_f64), signature),
            #[cfg(feature = "math-transcendental")]
            ("Math", "Pow") => match parameters_of(signature) {
                [SigType::R8, SigType::R8] => Some(intrinsic!(math_pow_f64)),
                _ => None,
            },
            #[cfg(feature = "math-transcendental")]
            ("Math", "Asin") => math_unary_f64_overload(intrinsic!(math_asin_f64), signature),
            #[cfg(feature = "math-transcendental")]
            ("Math", "Acos") => math_unary_f64_overload(intrinsic!(math_acos_f64), signature),
            #[cfg(feature = "math-transcendental")]
            ("Math", "Atan") => math_unary_f64_overload(intrinsic!(math_atan_f64), signature),
            #[cfg(feature = "math-transcendental")]
            ("Math", "Atan2") => match parameters_of(signature) {
                [SigType::R8, SigType::R8] => Some(intrinsic!(math_atan2_f64)),
                _ => None,
            },
            #[cfg(feature = "math-transcendental")]
            ("Math", "Sinh") => math_unary_f64_overload(intrinsic!(math_sinh_f64), signature),
            #[cfg(feature = "math-transcendental")]
            ("Math", "Cosh") => math_unary_f64_overload(intrinsic!(math_cosh_f64), signature),
            #[cfg(feature = "math-transcendental")]
            ("Math", "Tanh") => math_unary_f64_overload(intrinsic!(math_tanh_f64), signature),
            #[cfg(feature = "math-transcendental")]
            ("Math", "IEEERemainder") => match parameters_of(signature) {
                [SigType::R8, SigType::R8] => Some(intrinsic!(math_ieee_remainder_f64)),
                _ => None,
            },
            #[cfg(feature = "text")]
            ("Char", "IsDigit") => char_one_arg_overload(intrinsic!(char_is_digit), signature),
            #[cfg(feature = "text")]
            ("Char", "IsLetter") => char_one_arg_overload(intrinsic!(char_is_letter), signature),
            #[cfg(feature = "text")]
            ("Char", "IsLetterOrDigit") => {
                char_one_arg_overload(intrinsic!(char_is_letter_or_digit), signature)
            }
            #[cfg(feature = "text")]
            ("Char", "IsWhiteSpace") => char_one_arg_overload(intrinsic!(char_is_white_space), signature),
            #[cfg(feature = "text")]
            ("Char", "IsUpper") => char_one_arg_overload(intrinsic!(char_is_upper), signature),
            #[cfg(feature = "text")]
            ("Char", "IsLower") => char_one_arg_overload(intrinsic!(char_is_lower), signature),
            #[cfg(feature = "text")]
            ("Char", "ToUpper") => char_one_arg_overload(intrinsic!(char_to_upper), signature),
            #[cfg(feature = "text")]
            ("Char", "ToLower") => char_one_arg_overload(intrinsic!(char_to_lower), signature),
            #[cfg(feature = "NETMFv4_4")]
            ("Int32", "Parse") => one_string_overload(intrinsic!(int32_parse), signature),
            #[cfg(feature = "NETMFv4_4")]
            ("Int64", "Parse") => one_string_overload(intrinsic!(int64_parse), signature),
            #[cfg(feature = "NETMFv4_4")]
            ("Boolean", "Parse") => one_string_overload(intrinsic!(boolean_parse), signature),
            #[cfg(feature = "NETMFv4_4")]
            ("Convert", "ToInt32") => match parameters_of(signature) {
                [SigType::String] => Some(intrinsic!(int32_parse)),
                #[cfg(all(feature = "NETMFv4_4", feature = "float"))]
                [SigType::R8] => Some(intrinsic!(convert_to_int32_double)),
                _ => None,
            },
            #[cfg(feature = "NETMFv4_4")]
            ("Convert", "ToInt64") => one_string_overload(intrinsic!(int64_parse), signature),
            #[cfg(feature = "NETMFv4_4")]
            ("Convert", "ToBoolean") => match parameters_of(signature) {
                [SigType::String] => Some(intrinsic!(boolean_parse)),
                [SigType::I4] => Some(intrinsic!(convert_to_boolean_int)),
                _ => None,
            },
            #[cfg(feature = "NETMFv4_4")]
            ("Convert", "ToChar") => match parameters_of(signature) {
                [SigType::I4] => Some(intrinsic!(convert_to_char_int)),
                _ => None,
            },
            #[cfg(feature = "NETMFv4_4")]
            ("Convert", "ToByte") => match parameters_of(signature) {
                [SigType::I4] => Some(intrinsic!(convert_to_byte_int)),
                _ => None,
            },
            #[cfg(feature = "NETMFv4_4")]
            ("Convert", "ToString") => convert_to_string_overload(signature),
            _ => None,
        }
    }
}

/// Decodes a `#US` blob (UTF-16 little-endian code units followed by a one-byte
/// flag) into the code units the interpreter stores.
fn decode_user_string(blob: &[u8]) -> Vec<u16> {
    if blob.is_empty() {
        return Vec::new();
    }
    blob[..blob.len() - 1]
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect()
}

/// The interpreter's argument-slot count: signature parameters, plus one for the
/// implicit `this` of an instance method.
fn arg_count(method: &Method<'_>) -> u16 {
    let parameters = method.signature().map_or(0, |sig| sig.parameters.len());
    let this = usize::from(!method.is_static());
    u16::try_from(parameters + this).unwrap_or(u16::MAX)
}

/// The type arguments a generic copy's `!n` and `!!n` stand for (a generic type's nth parameter and a
/// generic method's, ECMA-335 6th ed II.23.2.12 and II.23.2.15), and the assembly each list's tokens
/// are written in. Empty for a method that is not a generic copy.
#[derive(Clone, Copy, Default)]
pub(crate) struct SlotGenerics<'a> {
    pub(crate) type_arguments: &'a [SigType],
    pub(crate) type_asm: u8,
    pub(crate) method_arguments: &'a [SigType],
    pub(crate) method_asm: u8,
}

/// Where a slot's signature can be read to tell an enum from another value type and to name a struct's
/// type, whatever order the loader meets the types in: the assembly whose tokens it is written in,
/// loaded as module assembly `asm`; the id of that assembly's first type, where the loader numbers its
/// types in row order; the index of every type loaded so far by name, for a `TypeRef` to another
/// assembly's; and the assemblies whose types that index names only once they are materialized (the
/// lazily loaded corlib), read by name.
#[derive(Clone, Copy)]
pub(crate) struct TypeSource<'a, 'pe> {
    pub(crate) assembly: &'a Assembly<'pe>,
    pub(crate) asm: u8,
    pub(crate) type_offset: Option<usize>,
    pub(crate) type_index: Option<&'a TypeNameIndex>,
    pub(crate) references: &'a [&'a Assembly<'a>],
}

/// The underlying integer of the enum the value-type `token`, in module assembly `asm`'s tokens, names,
/// if it names one (ECMA-335 6th ed II.14.3): the loader's record of the enum; else, read from `types`
/// where its assembly is `asm`'s, a type of that assembly by its `value__` field, whether or not the
/// loader has reached it yet, and a type of another assembly by the record of the type its name
/// resolves to in the loaded types' index.
fn enum_underlying(module: &Module, asm: u8, token: Token, types: Option<TypeSource<'_, '_>>) -> Option<PrimKind> {
    let recorded = |handle| module.enum_underlying_prim_by_handle(handle).and_then(CastPrim::prim_kind);
    let of_type = |type_id| module.type_handle_of(type_id).and_then(recorded);
    if let Some(kind) = recorded(asm_key(asm, token.0)).or_else(|| of_type(module.type_id_of(asm, token)?)) {
        return Some(kind);
    }
    let source = types.filter(|source| source.asm == asm)?;
    match token.table() {
        TYPE_DEF => metadata_enum_underlying(source.assembly, &source.assembly.type_def(token.row())?),
        TYPE_REF => {
            let (namespace, name) = source.assembly.type_token_full_name(token)?;
            if let Some(kind) = source
                .type_index
                .and_then(|index| index.get(&type_key(&namespace, &name)))
                .and_then(|id| module.type_handle_of(*id))
                .and_then(recorded)
            {
                return Some(kind);
            }
            // A type of an assembly loaded lazily is named by the index only once it is materialized,
            // and a type a body names only in a signature is not: its metadata is read by name.
            source.references.iter().find_map(|reference| {
                let type_def = reference.type_defs().find(|type_def| {
                    type_def.name().is_some_and(|row| row.name == name)
                        && reference
                            .type_token_full_name(type_def.token())
                            .is_some_and(|(row_namespace, _)| row_namespace == namespace)
                })?;
                metadata_enum_underlying(reference, &type_def)
            })
        }
        _ => None,
    }
}

/// The underlying integer of `type_def` of `assembly` when it is an enum: the type of its `value__`
/// instance field (ECMA-335 6th ed II.14.3), read from metadata.
fn metadata_enum_underlying(assembly: &Assembly<'_>, type_def: &TypeDef<'_>) -> Option<PrimKind> {
    if !is_enum_type(assembly, type_def.extends()) {
        return None;
    }
    let value = type_def.fields().find(|field| !field.is_static() && field.name() == Some("value__"))?;
    match value.signature()? {
        SigType::I1 => Some(PrimKind::I1),
        SigType::U1 | SigType::Boolean => Some(PrimKind::U1),
        SigType::I2 => Some(PrimKind::I2),
        SigType::U2 | SigType::Char => Some(PrimKind::U2),
        SigType::I4 | SigType::U4 => Some(PrimKind::I4),
        SigType::I8 | SigType::U8 => Some(PrimKind::I8),
        _ => None,
    }
}

/// The id of the value type `token`, in module assembly `asm`'s tokens, names: the type it is bound to;
/// else, through `types` where its assembly is `asm`'s, a type of that assembly by its row where the
/// loader numbers that assembly's types in row order, whether or not it has reached the type yet, and a
/// type of another assembly by the type its name resolves to in the loaded types' index. `None` for a
/// type the loader has not reached by either (one of the lazily loaded corlib it has not
/// materialized).
fn struct_type_id(module: &Module, asm: u8, token: Token, types: Option<TypeSource<'_, '_>>) -> Option<TypeId> {
    if let Some(id) = module.type_id_of(asm, token) {
        return Some(id);
    }
    let source = types.filter(|source| source.asm == asm)?;
    match token.table() {
        TYPE_DEF => {
            source.assembly.type_def(token.row())?;
            let row = usize::try_from(token.row()).ok()?.checked_sub(1)?;
            TypeId::try_from(source.type_offset?.checked_add(row)?).ok()
        }
        TYPE_REF => {
            let (namespace, name) = source.assembly.type_token_full_name(token)?;
            source.type_index?.get(&type_key(&namespace, &name)).copied()
        }
        _ => None,
    }
}

/// The value type of a [`SlotKind::Struct`] slot whose signature type, written in assembly `asm`'s
/// tokens, is `sig` ([`struct_type_id`]), and of `!n` or `!!n` the argument `generics` gives it. `None`
/// for a generic instantiation, whose type the monomorphizer makes.
pub(crate) fn slot_struct_type(
    module: &Module,
    asm: u8,
    sig: &SigType,
    generics: SlotGenerics<'_>,
    types: Option<TypeSource<'_, '_>>,
) -> Option<TypeId> {
    let argument = |arguments: &[SigType], index: &u32, argument_asm: u8| {
        let argument = arguments.get(usize::try_from(*index).ok()?)?;
        slot_struct_type(module, argument_asm, argument, SlotGenerics::default(), types)
    };
    match sig {
        SigType::ValueType(token) => struct_type_id(module, asm, *token, types),
        SigType::Var(index) => argument(generics.type_arguments, index, generics.type_asm),
        SigType::MVar(index) => argument(generics.method_arguments, index, generics.method_asm),
        _ => None,
    }
}

/// The declared kind of a slot whose signature type, written in assembly `asm`'s tokens, is `sig`
/// ([`SlotKind`]): an enum is its underlying integer (ECMA-335 6th ed II.14.3), told apart from another
/// value type through `types` where the loader has not recorded it yet ([`enum_underlying`]), an
/// unmanaged pointer a native int (I.12.1.1.1), a generic instantiation an object reference or a struct
/// as its definition is, and `!n` or `!!n` the kind of the argument `generics` gives it.
pub(crate) fn slot_kind(
    module: &Module,
    asm: u8,
    sig: &SigType,
    generics: SlotGenerics<'_>,
    types: Option<TypeSource<'_, '_>>,
) -> SlotKind {
    let argument = |arguments: &[SigType], index: &u32, argument_asm: u8| {
        usize::try_from(*index)
            .ok()
            .and_then(|index| arguments.get(index))
            .map_or(SlotKind::Unknown, |argument| slot_kind(module, argument_asm, argument, SlotGenerics::default(), types))
    };
    match sig {
        SigType::I1 => SlotKind::Primitive(PrimKind::I1),
        SigType::U1 | SigType::Boolean => SlotKind::Primitive(PrimKind::U1),
        SigType::I2 => SlotKind::Primitive(PrimKind::I2),
        SigType::U2 | SigType::Char => SlotKind::Primitive(PrimKind::U2),
        SigType::I4 | SigType::U4 => SlotKind::Primitive(PrimKind::I4),
        SigType::I8 | SigType::U8 => SlotKind::Primitive(PrimKind::I8),
        SigType::R4 => SlotKind::Primitive(PrimKind::F4),
        SigType::R8 => SlotKind::Primitive(PrimKind::F8),
        SigType::IntPtr | SigType::UIntPtr | SigType::Pointer(_) => SlotKind::Native,
        SigType::Object | SigType::String | SigType::Class(_) | SigType::SzArray(_) | SigType::Array { .. } => {
            SlotKind::Reference
        }
        SigType::ByRef(_) => SlotKind::ByRef,
        SigType::ValueType(token) => enum_underlying(module, asm, *token, types).map_or(SlotKind::Struct, SlotKind::Primitive),
        // An enum nested in a generic type is named through its instantiation, and is its underlying
        // integer at any instantiation.
        SigType::GenericInst { definition, .. } => match **definition {
            SigType::ValueType(token) => enum_underlying(module, asm, token, types).map_or(SlotKind::Struct, SlotKind::Primitive),
            _ => SlotKind::Reference,
        },
        SigType::Var(index) => argument(generics.type_arguments, index, generics.type_asm),
        SigType::MVar(index) => argument(generics.method_arguments, index, generics.method_asm),
        _ => SlotKind::Unknown,
    }
}

/// Whether an instance method of `type_def` takes `this` as a managed pointer: a value type's does
/// (ECMA-335 6th ed II.13.3), and `System.ValueType` and `System.Enum`, which derive from
/// `System.ValueType` but are reference types (II.13 and II.14.3), take an object reference.
pub(crate) fn this_is_managed_pointer(type_def: &TypeDef<'_>) -> bool {
    type_def.is_value_type() && !is_special_reference_base(type_def.name())
}

/// Records the declared kinds of `method`'s slots for the module method `id`: its arguments (`this`
/// first for an instance method, a managed pointer when `this_by_ref`, the `this` of a value type's
/// method, else an object reference) from its signature (ECMA-335 6th ed II.23.2.1), then its locals
/// from its local variable signature (II.23.2.6); and the type of each struct slot the loader can name
/// ([`slot_struct_type`]), whose layout places the bytes a pointer into the variable reaches.
pub(crate) fn record_slot_kinds(
    module: &mut Module,
    id: MethodId,
    asm: u8,
    method: &Method<'_>,
    this_by_ref: bool,
    generics: SlotGenerics<'_>,
    types: Option<TypeSource<'_, '_>>,
) {
    let typed = |sig: &SigType| {
        let kind = slot_kind(module, asm, sig, generics, types);
        let structure = if kind == SlotKind::Struct { slot_struct_type(module, asm, sig, generics, types) } else { None };
        (kind, structure)
    };
    let mut args = Vec::new();
    if !method.is_static() {
        args.push((if this_by_ref { SlotKind::ByRef } else { SlotKind::Reference }, None));
    }
    if let Some(signature) = method.signature() {
        args.extend(signature.parameters.iter().map(&typed));
    }
    let locals: Vec<(SlotKind, Option<TypeId>)> = method.local_variable_slots().iter().map(|local| typed(&local.ty)).collect();
    let kinds = |slots: &[(SlotKind, Option<TypeId>)]| slots.iter().map(|&(kind, _)| kind).collect::<Vec<_>>();
    module.set_method_slot_kinds(id, &kinds(&args), &kinds(&locals));
    for (argument, slots) in [(true, &args), (false, &locals)] {
        for (slot, &(_, structure)) in slots.iter().enumerate() {
            if let Some(type_id) = structure {
                module.set_method_slot_struct_type(id, argument, slot, type_id);
            }
        }
    }
}
