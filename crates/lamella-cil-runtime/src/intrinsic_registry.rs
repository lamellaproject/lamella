//! The intrinsic registry: every intrinsic under a BUILD-STABLE id (FNV-1a of the
//! function's own name), so a baked image records ids and a booting module rebinds
//! them to this build's function pointers. Ids derive from names, so ADDING a row can
//! never disturb an existing one; a feature-gated intrinsic simply has no entry in a
//! build without the feature, and an image needing it fails the rebind loudly.

use crate::intrinsics::*;
use crate::module::IntrinsicFn;

/// One registry row: the stable id is DERIVED from the intrinsic's name right here
/// (the same fold the bind-time stamp uses), so an entry can never carry a
/// mistranscribed literal -- the id and the function cannot disagree by construction.
macro_rules! entry {
    ($name:ident) => {
        (intrinsic_id(stringify!($name)), $name)
    };
}

/// Every intrinsic this build compiles, as `(stable id, function)`.
static REGISTRY: &[(u32, IntrinsicFn)] = &[
    #[cfg(feature = "reflection")]
    entry!(activator_create_instance),
    #[cfg(feature = "varargs")]
    entry!(arg_iterator_cookie),
    #[cfg(feature = "varargs")]
    entry!(arg_iterator_get),
    #[cfg(feature = "varargs")]
    entry!(arg_iterator_remaining),
    entry!(app_domain_friendly_name),
    #[cfg(feature = "reflection")]
    entry!(app_domain_assemblies),
    entry!(array_can_write_as),
    entry!(array_clear_range),
    entry!(array_copy_range),
    entry!(array_clone),
    entry!(array_clone_range),
    entry!(array_create_instance),
    entry!(array_element_type),
    entry!(array_empty),
    entry!(array_get_value),
    entry!(array_rank),
    entry!(array_set_value),
    #[cfg(feature = "reflection")]
    entry!(assembly_entry_point),
    #[cfg(feature = "reflection")]
    entry!(assembly_full_name),
    #[cfg(feature = "reflection")]
    entry!(assembly_get_type),
    #[cfg(feature = "reflection")]
    entry!(assembly_get_types),
    #[cfg(feature = "float")]
    entry!(bitconverter_double_to_int64_bits),
    #[cfg(feature = "float")]
    entry!(bitconverter_int32_bits_to_single),
    #[cfg(feature = "float")]
    entry!(bitconverter_int64_bits_to_double),
    #[cfg(feature = "float")]
    entry!(bitconverter_single_to_int32_bits),
    #[cfg(feature = "board-buses")]
    entry!(board_buses_length),
    #[cfg(feature = "board-buses")]
    entry!(board_buses_word),
    #[cfg(feature = "NETMFv4_4")]
    entry!(boolean_parse),
    entry!(boolean_to_string),
    entry!(buffer_block_copy),
    entry!(buffer_byte_length),
    #[cfg(feature = "text")]
    entry!(char_is_digit),
    #[cfg(feature = "text")]
    entry!(char_is_letter),
    #[cfg(feature = "text")]
    entry!(char_is_letter_or_digit),
    #[cfg(feature = "text")]
    entry!(char_is_lower),
    #[cfg(feature = "text")]
    entry!(char_is_upper),
    #[cfg(feature = "text")]
    entry!(char_is_white_space),
    #[cfg(feature = "text")]
    entry!(char_to_lower),
    entry!(char_to_string),
    #[cfg(feature = "text")]
    entry!(char_to_upper),
    entry!(clock_is_set),
    entry!(clock_monotonic_millis),
    entry!(clock_set_ticks),
    entry!(clock_wall_changed),
    #[cfg(feature = "collections")]
    entry!(collection_contains),
    #[cfg(feature = "collections")]
    entry!(collection_push),
    entry!(console_set_new_line),
    entry!(console_write),
    entry!(console_write_bool),
    entry!(console_write_char),
    #[cfg(feature = "float")]
    entry!(console_write_double),
    entry!(console_write_int32),
    entry!(console_write_int64),
    entry!(console_write_uint32),
    entry!(console_write_uint64),
    entry!(console_write_line),
    entry!(console_write_line_bool),
    entry!(console_write_line_char),
    #[cfg(feature = "float")]
    entry!(console_write_line_double),
    entry!(console_write_line_empty),
    entry!(console_write_line_int32),
    entry!(console_write_line_int64),
    entry!(console_write_line_object),
    #[cfg(feature = "float")]
    entry!(console_write_line_single),
    entry!(console_write_line_uint32),
    entry!(console_write_line_uint64),
    #[cfg(feature = "float")]
    entry!(console_write_single),
    #[cfg(feature = "reflection")]
    entry!(constructor_invoke),
    #[cfg(feature = "NETMFv4_4")]
    entry!(convert_to_boolean_int),
    #[cfg(feature = "NETMFv4_4")]
    entry!(convert_to_byte_int),
    #[cfg(feature = "NETMFv4_4")]
    entry!(convert_to_char_int),
    #[cfg(feature = "float")]
    entry!(convert_to_int32_double),
    entry!(datetime_now_ticks),
    entry!(debug_write),
    entry!(decimal_add),
    entry!(decimal_compare),
    entry!(decimal_divide),
    #[cfg(feature = "float")]
    entry!(decimal_from_double),
    entry!(decimal_multiply),
    entry!(decimal_remainder),
    entry!(decimal_subtract),
    #[cfg(feature = "float")]
    entry!(decimal_to_double),
    entry!(delegate_clone),
    entry!(delegate_combine),
    entry!(delegate_copy_entries),
    entry!(delegate_entries),
    entry!(delegate_equals),
    entry!(delegate_equals_object),
    entry!(delegate_get_hash_code),
    entry!(delegate_not_equals),
    entry!(delegate_remove),
    entry!(delegate_target),
    entry!(dns_resolve_host),
    #[cfg(feature = "float")]
    entry!(double_parse),
    #[cfg(feature = "float")]
    entry!(double_to_exponential),
    #[cfg(feature = "float")]
    entry!(double_to_fixed),
    #[cfg(feature = "float")]
    entry!(double_to_string),
    entry!(drive_filesystems),
    entry!(drive_format),
    entry!(drive_kind),
    entry!(drive_mount_removable),
    entry!(drive_names),
    entry!(drive_total_size),
    entry!(enum_format),
    entry!(enum_get_name),
    entry!(enum_get_names),
    entry!(enum_get_values),
    entry!(enum_has_flag),
    entry!(enum_is_defined),
    entry!(enum_parse),
    entry!(enum_to_object_core),
    entry!(enum_to_string_format),
    entry!(environment_exit),
    entry!(environment_get_command_line),
    entry!(environment_get_command_line_args),
    entry!(environment_get_entries),
    entry!(environment_get_os_version),
    entry!(environment_get_variable),
    entry!(environment_has_provider),
    entry!(environment_processor_count),
    entry!(environment_temp_path),
    entry!(environment_tick_count),
    entry!(environment_uses_line_feed),
    entry!(exception_ctor),
    entry!(exception_get_message),
    entry!(exception_runtime_inner_exception),
    entry!(exception_runtime_message),
    #[cfg(feature = "reflection")]
    entry!(field_get_raw_constant),
    #[cfg(feature = "reflection")]
    entry!(field_get_value),
    #[cfg(feature = "reflection")]
    entry!(field_is_literal),
    #[cfg(feature = "reflection")]
    entry!(field_is_static),
    #[cfg(feature = "reflection")]
    entry!(field_set_value),
    entry!(fs_close),
    entry!(fs_create_dir),
    entry!(fs_delete_dir),
    entry!(fs_delete_file),
    entry!(fs_dir_exists),
    entry!(fs_file_exists),
    entry!(fs_flush),
    entry!(fs_length),
    entry!(fs_list),
    entry!(fs_move),
    entry!(fs_open),
    entry!(fs_read),
    entry!(fs_seek),
    entry!(fs_set_length),
    entry!(fs_write),
    #[cfg(feature = "gc")]
    entry!(gc_collect),
    entry!(get_custom_attributes),
    #[cfg(feature = "reflection")]
    entry!(get_custom_attributes_of_type),
    entry!(initialize_array),
    #[cfg(feature = "NETMFv4_4")]
    entry!(int32_parse),
    entry!(int32_to_string),
    #[cfg(feature = "NETMFv4_4")]
    entry!(int64_parse),
    entry!(int64_to_string),
    entry!(interlocked_compare_exchange),
    entry!(intptr_from_raw_value),
    entry!(intptr_size),
    entry!(intptr_to_raw_value),
    #[cfg(feature = "reflection")]
    entry!(is_custom_attribute_defined),
    #[cfg(feature = "collections")]
    entry!(list_add),
    #[cfg(feature = "collections")]
    entry!(list_clear),
    #[cfg(feature = "collections")]
    entry!(list_get_count),
    #[cfg(feature = "collections")]
    entry!(list_get_item),
    #[cfg(feature = "collections")]
    entry!(list_insert),
    #[cfg(feature = "collections")]
    entry!(list_remove_at),
    #[cfg(feature = "collections")]
    entry!(list_set_item),
    #[cfg(feature = "collections")]
    entry!(map_add),
    #[cfg(feature = "collections")]
    entry!(map_contains),
    #[cfg(feature = "collections")]
    entry!(map_get_count),
    #[cfg(feature = "collections")]
    entry!(map_get_item),
    #[cfg(feature = "collections")]
    entry!(map_remove),
    #[cfg(feature = "collections")]
    entry!(map_set_item),
    entry!(marshal_alloc_hglobal),
    entry!(marshal_free_hglobal),
    entry!(marshal_read_byte),
    entry!(marshal_read_int16),
    entry!(marshal_read_int32),
    entry!(marshal_read_int64),
    entry!(marshal_size_of),
    entry!(marshal_write_byte),
    entry!(marshal_write_int16),
    entry!(marshal_write_int32),
    entry!(marshal_write_int64),
    #[cfg(feature = "float")]
    entry!(math_abs_f64),
    #[cfg(feature = "NETMFv4_4")]
    entry!(math_abs_int32),
    #[cfg(feature = "NETMFv4_4")]
    entry!(math_abs_int64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_acos_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_asin_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_atan2_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_atan_f64),
    #[cfg(feature = "float")]
    entry!(math_ceiling_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_cos_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_cosh_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_exp_f64),
    #[cfg(feature = "float")]
    entry!(math_floor_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_ieee_remainder_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_log10_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_log_base_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_log_f64),
    #[cfg(feature = "float")]
    entry!(math_max_f64),
    #[cfg(feature = "NETMFv4_4")]
    entry!(math_max_int32),
    #[cfg(feature = "NETMFv4_4")]
    entry!(math_max_int64),
    #[cfg(feature = "float")]
    entry!(math_min_f64),
    #[cfg(feature = "NETMFv4_4")]
    entry!(math_min_int32),
    #[cfg(feature = "NETMFv4_4")]
    entry!(math_min_int64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_pow_f64),
    #[cfg(feature = "float")]
    entry!(math_round_f64),
    #[cfg(feature = "float")]
    entry!(math_sign_f64),
    #[cfg(feature = "NETMFv4_4")]
    entry!(math_sign_int32),
    #[cfg(feature = "NETMFv4_4")]
    entry!(math_sign_int64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_sin_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_sinh_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_sqrt_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_tan_f64),
    #[cfg(feature = "math-transcendental")]
    entry!(math_tanh_f64),
    #[cfg(feature = "float")]
    entry!(math_truncate_f64),
    entry!(md_array_address),
    entry!(md_array_get),
    entry!(md_array_get_length),
    entry!(md_array_length),
    entry!(md_array_set),
    #[cfg(feature = "reflection")]
    entry!(member_declaring_type),
    #[cfg(feature = "reflection")]
    entry!(member_get_type),
    entry!(mmio_read32),
    entry!(mmio_write32),
    entry!(mmio_read8),
    entry!(mmio_write8),
    entry!(mmio_read16),
    entry!(mmio_write16),
    #[cfg(feature = "reflection")]
    entry!(method_invoke),
    #[cfg(feature = "reflection")]
    entry!(method_is_abstract),
    #[cfg(feature = "reflection")]
    entry!(method_is_final),
    #[cfg(feature = "reflection")]
    entry!(method_is_open),
    #[cfg(feature = "reflection")]
    entry!(method_get_parameter_row),
    #[cfg(feature = "reflection")]
    entry!(method_first_misfit),
    #[cfg(feature = "reflection")]
    entry!(method_is_public),
    #[cfg(feature = "reflection")]
    entry!(method_is_static),
    #[cfg(feature = "reflection")]
    entry!(method_is_virtual),
    #[cfg(feature = "reflection")]
    entry!(method_parameter_count),
    #[cfg(feature = "reflection")]
    entry!(method_parameter_custom_attributes),
    #[cfg(feature = "reflection")]
    entry!(method_parameter_name),
    #[cfg(feature = "reflection")]
    entry!(method_parameter_type),
    #[cfg(feature = "reflection")]
    entry!(method_signature_type_name),
    #[cfg(feature = "reflection")]
    entry!(method_parameters_are),
    #[cfg(feature = "reflection")]
    entry!(module_get_assembly),
    entry!(monitor_enter),
    entry!(monitor_exit),
    entry!(monitor_is_entered),
    entry!(monitor_pulse),
    entry!(monitor_pulse_all),
    entry!(monitor_try_enter),
    entry!(monitor_try_enter_timeout),
    entry!(monitor_wait),
    entry!(monitor_wait_timed_out),
    entry!(monitor_wait_timeout),
    entry!(net_change_count),
    entry!(net_iface_count),
    entry!(net_iface_flags),
    entry!(net_iface_gateway),
    entry!(net_iface_ipv4),
    entry!(net_iface_oper_status),
    entry!(net_iface_subnet),
    entry!(net_iface_type),
    entry!(net_is_available),
    entry!(object_ctor),
    entry!(object_get_type),
    entry!(object_get_hash_code),
    entry!(object_memberwise_clone),
    entry!(object_reference_equals),
    entry!(object_to_string),
    entry!(pin_callback_thread),
    #[cfg(feature = "collections")]
    entry!(queue_dequeue),
    #[cfg(feature = "collections")]
    entry!(queue_peek),
    entry!(reflect_handle_equals),
    entry!(reflect_handle_not_equals),
    #[cfg(feature = "finalizers")]
    entry!(reregister_finalize),
    entry!(serial_bytes_to_read),
    entry!(serial_bytes_to_write),
    entry!(serial_close),
    entry!(serial_discard_in),
    entry!(serial_discard_out),
    entry!(serial_flush),
    entry!(serial_open),
    entry!(serial_read),
    entry!(serial_write),
    #[cfg(feature = "float")]
    entry!(single_parse),
    #[cfg(feature = "float")]
    entry!(single_to_exponential),
    #[cfg(feature = "float")]
    entry!(single_to_fixed),
    #[cfg(feature = "float")]
    entry!(single_to_string),
    entry!(socket_accept),
    entry!(socket_close),
    entry!(socket_connect_poll),
    entry!(socket_connect_start),
    entry!(socket_listen),
    entry!(socket_local_port),
    entry!(socket_recv),
    entry!(socket_send),
    entry!(socket_set_recv_timeout),
    entry!(socket_udp_bind),
    entry!(socket_udp_max_datagram),
    entry!(socket_udp_recv_from),
    entry!(socket_udp_send_to),
    #[cfg(feature = "collections")]
    entry!(stack_peek),
    #[cfg(feature = "collections")]
    entry!(stack_pop),
    entry!(storage_is_mounted),
    entry!(storage_mount_ram),
    entry!(storage_mount_sd_over_spi),
    entry!(storage_mount_sd_over_spi_bus),
    entry!(storage_unmount),
    entry!(string_concat),
    entry!(string_concat3),
    entry!(string_concat_object2),
    entry!(string_concat_object3),
    entry!(string_create_from_chars),
    entry!(string_ctor_char_array),
    entry!(string_ctor_char_array_range),
    entry!(string_ctor_char_ptr),
    entry!(string_ctor_char_ptr_range),
    entry!(string_ctor_char_repeat),
    #[cfg(feature = "text")]
    entry!(string_contains),
    #[cfg(feature = "text")]
    entry!(string_ends_with),
    entry!(string_equals),
    entry!(string_get_chars),
    entry!(string_get_length),
    entry!(string_get_pinnable_reference),
    entry!(runtime_helpers_offset_to_string_data),
    #[cfg(feature = "text")]
    entry!(string_index_of_char),
    #[cfg(feature = "text")]
    entry!(string_index_of_string),
    #[cfg(feature = "text")]
    entry!(string_insert),
    entry!(string_intern),
    entry!(string_is_interned),
    entry!(string_is_null_or_empty),
    #[cfg(feature = "text")]
    entry!(string_join),
    #[cfg(feature = "text")]
    entry!(string_last_index_of_char),
    entry!(string_not_equals),
    #[cfg(feature = "text")]
    entry!(string_pad_left),
    #[cfg(feature = "text")]
    entry!(string_pad_right),
    #[cfg(feature = "text")]
    entry!(string_remove),
    #[cfg(feature = "text")]
    entry!(string_replace_char),
    #[cfg(feature = "text")]
    entry!(string_replace_string),
    #[cfg(feature = "text")]
    entry!(string_split_char),
    #[cfg(feature = "text")]
    entry!(string_starts_with),
    entry!(string_substring),
    entry!(string_substring_len),
    #[cfg(feature = "text")]
    entry!(string_to_char_array),
    #[cfg(feature = "text")]
    entry!(string_to_lower),
    #[cfg(feature = "text")]
    entry!(string_to_upper),
    #[cfg(feature = "text")]
    entry!(string_trim),
    #[cfg(feature = "finalizers")]
    entry!(suppress_finalize),
    entry!(thread_current),
    entry!(thread_finished),
    entry!(thread_join),
    entry!(thread_join_timeout),
    entry!(thread_sleep),
    entry!(thread_start),
    entry!(thread_yield),
    entry!(aead_import_key),
    entry!(aead_siv_decrypt),
    entry!(aead_siv_encrypt),
    entry!(tls_alpn_is),
    entry!(tls_check_identity),
    entry!(tls_client_config),
    entry!(tls_client_config_alpn),
    entry!(tls_client_config_identity),
    entry!(tls_client_new),
    entry!(tls_close),
    entry!(tls_close_notify),
    entry!(tls_default_stack),
    entry!(tls_drop_key),
    entry!(tls_exporter_key),
    entry!(tls_peer_alert),
    entry!(tls_peer_cert),
    entry!(tls_process),
    entry!(tls_read_plain),
    entry!(tls_read_tls),
    entry!(tls_server_config),
    entry!(tls_server_new),
    entry!(tls_session_flags),
    entry!(tls_wants_write),
    entry!(tls_write_plain),
    entry!(tls_write_tls),
    entry!(type_contains_generic_parameters),
    entry!(type_from_handle),
    #[cfg(feature = "reflection")]
    entry!(type_get_accessors),
    #[cfg(feature = "reflection")]
    entry!(type_get_assembly),
    entry!(type_get_array_rank),
    entry!(type_get_base_type),
    #[cfg(feature = "reflection")]
    entry!(type_get_constructor),
    entry!(type_get_element_type),
    #[cfg(feature = "reflection")]
    entry!(type_get_event_row),
    entry!(type_get_field),
    #[cfg(feature = "reflection")]
    entry!(type_get_fields),
    entry!(type_get_full_name),
    entry!(type_get_method),
    #[cfg(feature = "reflection")]
    entry!(type_get_methods),
    #[cfg(feature = "reflection")]
    entry!(type_get_module),
    entry!(type_get_name),
    #[cfg(feature = "exceptions")]
    entry!(type_initialization_exception_runtime_type_name),
    #[cfg(feature = "reflection")]
    entry!(type_get_namespace),
    entry!(type_get_property),
    #[cfg(feature = "reflection")]
    entry!(type_get_property_row),
    #[cfg(feature = "reflection")]
    entry!(type_is_abstract),
    entry!(type_is_array),
    entry!(type_is_assignable_from),
    entry!(type_is_class),
    entry!(type_is_enum),
    entry!(type_is_generic_type),
    entry!(type_is_generic_type_definition),
    entry!(type_is_interface),
    #[cfg(feature = "reflection")]
    entry!(type_is_not_public),
    entry!(type_is_pointer),
    #[cfg(feature = "reflection")]
    entry!(type_is_public),
    entry!(type_is_value_type),
    entry!(type_property_custom_attributes),
    #[cfg(feature = "reflection")]
    entry!(type_event_custom_attributes),
    entry!(value_type_equals),
    entry!(value_type_field_at),
    entry!(value_type_get_hash_code),
    #[cfg(feature = "finalizers")]
    entry!(wait_for_pending_finalizers),
    #[cfg(feature = "gc")]
    entry!(weak_make_cell),
    #[cfg(feature = "gc")]
    entry!(weak_read_cell),
    #[cfg(feature = "gc")]
    entry!(weak_write_cell),
    #[cfg(feature = "wifi")]
    entry!(wifi_disconnect),
    #[cfg(feature = "wifi")]
    entry!(wifi_join_start),
    #[cfg(feature = "wifi")]
    entry!(wifi_join_stored),
    #[cfg(feature = "wifi")]
    entry!(wifi_radio),
    #[cfg(feature = "wifi")]
    entry!(wifi_record_clear),
    #[cfg(feature = "wifi")]
    entry!(wifi_record_read),
    #[cfg(feature = "wifi")]
    entry!(wifi_record_set_boot),
    #[cfg(feature = "wifi")]
    entry!(wifi_record_write),
    #[cfg(feature = "wifi")]
    entry!(wifi_state),
    #[cfg(feature = "runtime-async")]
    entry!(async_suspend),
    #[cfg(feature = "runtime-async")]
    entry!(async_resume),
];

/// The intrinsic-ABI LEVEL a target advertises in its Lamella Link profile identity. Bump it ONLY
/// when an EXISTING intrinsic id's semantics change incompatibly -- adding or removing intrinsics
/// already changes [`registry_fingerprint`] (the surface CONTENT hash), not the level.
pub const INTRINSIC_ABI: u16 = 1;

/// Every intrinsic id this build registers, in registry order -- the resident-surface listing a
/// Lamella Link `PROFILE_MANIFEST` carries (a resident corlib is compatible
/// iff its `[RuntimeProvided]` demand set is a SUBSET of these).
pub fn registry_ids() -> impl Iterator<Item = u32> {
    REGISTRY.iter().map(|(id, _)| *id)
}

/// A short display name for THIS build's intrinsic surface -- the Lamella Link profile identity's
/// name hint. Derived from the same features that shape [`REGISTRY`], so it cannot drift from
/// [`registry_fingerprint`]: the desktop superset is "full", the NETMF-conformant device tier
/// "netmf-v4_4", the bcl floor "kernel-floor".
pub fn profile_name() -> &'static str {
    if cfg!(feature = "varargs") || cfg!(feature = "typed-references") {
        "full"
    } else if cfg!(feature = "NETMFv4_4") {
        "netmf-v4_4"
    } else {
        "kernel-floor"
    }
}

/// The stable registry id of an intrinsic named `name`: FNV-1a-32 of the fn's own name -- the SAME
/// scheme `REGISTRY` uses. A binder stamps this at bind time (`intrinsic_id(stringify!(the_fn))`) so
/// the bake records the id WITHOUT a function-pointer comparison, which is unreliable on wasm32 (a fn
/// can occupy more than one indirect-function-table slot, so the bound fn may not compare equal to the
/// registered one for the same logical intrinsic).
#[must_use]
pub const fn intrinsic_id(name: &str) -> u32 {
    let bytes = name.as_bytes();
    let mut hash: u32 = 0x811c_9dc5;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u32;
        hash = hash.wrapping_mul(0x0100_0193);
        i += 1;
    }
    hash
}

/// The intrinsics that answer an assembly value, by registry id: `Type.Assembly`, `Module.Assembly` and
/// the application domain's assemblies. An assembly value dispatches as the class library's internal
/// `System.Reflection.RuntimeAssembly`, which no code names, so a module that holds one of these holds
/// that class too: the lazily loaded class library materializes it with them, and the bake-time trim
/// keeps it once one of them is kept.
pub const ASSEMBLY_VALUE_PRODUCERS: [u32; 3] = [
    intrinsic_id("type_get_assembly"),
    intrinsic_id("module_get_assembly"),
    intrinsic_id("app_domain_assemblies"),
];

/// The intrinsic that answers a module value, `Type.Module`, by registry id. The value is an instance of
/// `System.Reflection.Module`, which a program can hold and name nowhere but in a signature, so the class comes
/// with the intrinsic as `RuntimeAssembly` does with [`ASSEMBLY_VALUE_PRODUCERS`].
pub const MODULE_VALUE_PRODUCERS: [u32; 1] = [intrinsic_id("type_get_module")];

/// The intrinsics that read custom attributes. An image has the attributes of what it keeps where it keeps one of them.
pub const ATTRIBUTE_READERS: [u32; 6] = [
    intrinsic_id("get_custom_attributes"),
    intrinsic_id("get_custom_attributes_of_type"),
    intrinsic_id("is_custom_attribute_defined"),
    intrinsic_id("type_property_custom_attributes"),
    intrinsic_id("type_event_custom_attributes"),
    intrinsic_id("method_parameter_custom_attributes"),
];

/// The kinds of members that a type's lookups hand to managed code. Each intrinsic that looks members up finds
/// one kind of them, so a module that holds none of these intrinsics hands out no member, and in one that holds
/// some, nothing reads what is recorded of the other kinds and no `Invoke` runs their bodies.
///
/// The lazily loaded class library brings in the members of its own types by this, and the bake-time trim keeps
/// members by it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemberLookups(u8);

impl MemberLookups {
    /// No lookup.
    pub const NONE: MemberLookups = MemberLookups(0);
    /// Every lookup there is.
    pub const ALL: MemberLookups = MemberLookups(0b1_1111);
    /// The lookups that find fields.
    pub const FIELDS: MemberLookups = MemberLookups(0b1);
    /// The lookups that find methods, the accessors of properties and events among them.
    const METHODS: MemberLookups = MemberLookups(0b10);
    /// The lookup that finds the accessors alone, for `Type.GetProperties` and its like.
    const ACCESSORS: MemberLookups = MemberLookups(0b100);
    /// The lookup that finds constructors.
    pub const CONSTRUCTORS: MemberLookups = MemberLookups(0b1000);
    /// The lookups that find the metadata rows of properties and events, which their attributes are read through.
    pub const ROWS: MemberLookups = MemberLookups(0b1_0000);

    /// The lookups that find the method or constructor called `name`. An accessor is known by the beginning of
    /// its name, as the lookup of accessors knows it.
    #[must_use]
    pub fn of_method(name: &str) -> MemberLookups {
        if name == ".ctor" {
            return MemberLookups::CONSTRUCTORS;
        }
        if ["get_", "set_", "add_", "remove_"].iter().any(|prefix| name.starts_with(prefix)) {
            return MemberLookups(MemberLookups::METHODS.0 | MemberLookups::ACCESSORS.0);
        }
        MemberLookups::METHODS
    }

    /// These lookups, and the intrinsic `id` where it is one.
    #[must_use]
    pub fn with(self, id: u32) -> MemberLookups {
        const KINDS: [(u32, MemberLookups); 9] = [
            (intrinsic_id("type_get_field"), MemberLookups::FIELDS),
            (intrinsic_id("type_get_fields"), MemberLookups::FIELDS),
            (intrinsic_id("type_get_method"), MemberLookups::METHODS),
            (intrinsic_id("type_get_methods"), MemberLookups::METHODS),
            (intrinsic_id("type_get_accessors"), MemberLookups(0b1_0100)),
            (intrinsic_id("type_get_constructor"), MemberLookups::CONSTRUCTORS),
            (intrinsic_id("type_get_property"), MemberLookups::ROWS),
            (intrinsic_id("type_get_property_row"), MemberLookups::ROWS),
            (intrinsic_id("type_get_event_row"), MemberLookups::ROWS),
        ];
        KINDS.iter().find(|(lookup, _)| *lookup == id).map_or(self, |&(_, kind)| self.and(kind))
    }

    /// These lookups and `others`.
    #[must_use]
    pub fn and(self, others: MemberLookups) -> MemberLookups {
        MemberLookups(self.0 | others.0)
    }

    /// Whether any of `others` is among these.
    #[must_use]
    pub fn any_of(self, others: MemberLookups) -> bool {
        self.0 & others.0 != 0
    }

    /// Whether there is none.
    #[must_use]
    pub fn is_none(self) -> bool {
        self == MemberLookups::NONE
    }

    /// Whether one of these finds the method or constructor called `name`.
    #[must_use]
    pub fn find_method(self, name: &str) -> bool {
        self.any_of(MemberLookups::of_method(name))
    }
}

/// The intrinsic that answers the program's entry point as a member, by registry id: the one member that managed
/// code is handed without a lookup on its type ([`MemberLookups`]).
pub const ENTRY_POINT_MEMBER: u32 = intrinsic_id("assembly_entry_point");

/// The stable id of `func`, for the bake (`None` if it is not a registered intrinsic).
#[allow(unpredictable_function_pointer_comparisons)]
#[must_use]
pub fn intrinsic_id_of(func: IntrinsicFn) -> Option<u32> {
    REGISTRY
        .iter()
        .find(|(_, registered)| *registered == func)
        .map(|(id, _)| *id)
}

/// The function registered under `id` in THIS build (`None` = the image was baked by a
/// profile with an intrinsic this build lacks).
#[must_use]
pub fn intrinsic_by_id(id: u32) -> Option<IntrinsicFn> {
    REGISTRY
        .iter()
        .find(|(registered, _)| *registered == id)
        .map(|(_, func)| *func)
}

/// This build's registry position of `id` -- the compact form a booted module keeps per method
/// (a `u16` instead of a function pointer), resolved back by [`intrinsic_at`] in one indexed
/// read of the static table.
#[must_use]
pub fn intrinsic_index_of(id: u32) -> Option<u16> {
    REGISTRY
        .iter()
        .position(|(registered, _)| *registered == id)
        .map(|position| position as u16)
}

/// The function at a registry `index` from [`intrinsic_index_of`].
#[must_use]
pub fn intrinsic_at(index: u16) -> Option<IntrinsicFn> {
    REGISTRY.get(index as usize).map(|(_, func)| *func)
}

/// The stable id at a registry `index` -- [`intrinsic_at`]'s companion, for a caller that needs to
/// know WHICH intrinsic a baked method is rather than to call it.
///
/// A function pointer cannot answer that question: two intrinsics with identical bodies may be
/// merged onto one address, and several of them exist deliberately (an identity anchor whose
/// behavior is supplied by the interpreter has nothing in its body to tell it apart). The id is
/// derived from the name, so it separates them.
///
/// Crate-private: [`Module::intrinsic_id`](crate::module::Module) is the form a caller wants, and
/// an index is this module's own bookkeeping.
#[must_use]
#[cfg(all(feature = "code-in-place", any(feature = "bcl", test)))]
pub(crate) fn id_at(index: u16) -> Option<u32> {
    REGISTRY.get(index as usize).map(|(id, _)| *id)
}

/// A fingerprint of THIS build's registry (FNV-1a over the id sequence). A baked image records
/// the baking build's fingerprint beside its in-record index hints; a booting build whose
/// fingerprint matches reads the hints straight from flash (zero resident index state), and any
/// other build falls back to resolving ids at boot.
#[must_use]
pub fn registry_fingerprint() -> u64 {
    let mut hash = 0xCBF2_9CE4_8422_2325u64;
    for (id, _) in REGISTRY {
        for byte in id.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
        }
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_ids_are_unique() {
        for (index, (id, _)) in REGISTRY.iter().enumerate() {
            for (other, _) in REGISTRY.iter().skip(index + 1) {
                assert_ne!(id, other, "fnv collision -- rename one intrinsic");
            }
        }
    }

    #[test]
    fn ids_round_trip_to_the_same_function() {
        for (id, func) in REGISTRY {
            let back = intrinsic_by_id(*id).expect("registered id resolves");
            #[allow(unpredictable_function_pointer_comparisons)]
            let same = back == *func;
            assert!(same, "id 0x{id:08X} resolves to its own function");
        }
    }

    #[test]
    fn intrinsic_id_reproduces_the_registry_scheme() {
        assert_eq!(intrinsic_id("object_ctor"), 0x2BA7_5CFD);
        assert_eq!(intrinsic_id("initialize_array"), 0x1798_56F1);
        assert_eq!(intrinsic_id("console_write"), 0x5B30_A692);
        assert_eq!(intrinsic_id("array_clone"), 0x70AB_44F0);
        assert_eq!(intrinsic_id("string_concat"), 0xF106_E8DD);
        assert_eq!(intrinsic_id("mmio_write32"), 0xF37A_3AFA);
        assert_eq!(intrinsic_id("mmio_read8"), 0x8B9D_EF8C);
        assert_eq!(intrinsic_id("mmio_write8"), 0xA004_2EBD);
        assert_eq!(intrinsic_id("mmio_read16"), 0x75B6_1213);
        assert_eq!(intrinsic_id("mmio_write16"), 0x5F7F_622C);
    }

    /// Each lookup finds its own kind of member. The table of [`MemberLookups::with`] names the lookups, and a name
    /// misspelled there would be an id that no module holds: a board would then bring in no member for that lookup.
    #[cfg(feature = "reflection")]
    #[test]
    fn each_lookup_finds_its_own_kind_of_member() {
        let found_by = |lookup: &str| {
            let id = intrinsic_id(lookup);
            assert!(intrinsic_by_id(id).is_some(), "{lookup} is no registered intrinsic");
            MemberLookups::NONE.with(id)
        };
        for lookup in ["type_get_method", "type_get_methods"] {
            let methods = found_by(lookup);
            assert!(methods.find_method("Step") && methods.find_method("get_Count"), "{lookup}");
            assert!(!methods.find_method(".ctor") && !methods.any_of(MemberLookups::FIELDS), "{lookup}");
        }
        let accessors = found_by("type_get_accessors");
        for accessor in ["get_Count", "set_Count", "add_Changed", "remove_Changed"] {
            assert!(accessors.find_method(accessor), "{accessor}");
        }
        assert!(!accessors.find_method("Step") && !accessors.find_method("Get") && !accessors.find_method(".ctor"));
        assert!(accessors.any_of(MemberLookups::ROWS), "the row of the property tells its accessor from another method");
        let constructors = found_by("type_get_constructor");
        assert!(constructors.find_method(".ctor") && !constructors.find_method("Step"));
        for lookup in ["type_get_field", "type_get_fields"] {
            assert_eq!(found_by(lookup), MemberLookups::FIELDS, "{lookup}");
        }
        for lookup in ["type_get_property", "type_get_property_row", "type_get_event_row"] {
            assert_eq!(found_by(lookup), MemberLookups::ROWS, "{lookup}");
        }
        assert!(found_by("object_ctor").is_none(), "an intrinsic that looks no member up");
    }
}
