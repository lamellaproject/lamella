//! Bind the ten signatures in I.8.4.5 of the runtime async draft. MethodSpec
//! supplies the instantiation, while its parent names the open signature
//! (ECMA-335 II.22.29 and II.23.2.15).

use super::AsyncMethod;
use crate::{
    Assembly, Method, Reader, SigType, TypeDef, TypeName,
    flags::{method_attr, type_attr},
    signature::{calling, read_type},
    tables::table,
};
use alloc::{boxed::Box, collections::BTreeMap, format, string::String, vec::Vec};
use lamella_token::Token;

const SERVICES: &str = "System.Runtime.CompilerServices";
const TASKS: &str = "System.Threading.Tasks";
const BAD_SIGNATURE: &str = "invalid AsyncHelpers signature";
const BAD_SCOPE: &str = "incompatible core library reference";
const NOTIFY: &str = "INotifyCompletion";
const CRITICAL: &str = "ICriticalNotifyCompletion";

/// Suspension operations, independent of which task types a runtime provides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Helper {
    /// Wait for a Task with no result.
    Task,
    /// Take the result of a `Task<T>`.
    TaskOfT,
    /// Wait for a ValueTask with no result.
    ValueTask,
    /// Take the result of a `ValueTask<T>`.
    ValueTaskOfT,
    /// Wait for a configured Task.
    ConfiguredTask,
    /// Take the result of a configured `Task<T>`.
    ConfiguredTaskOfT,
    /// Wait for a configured ValueTask.
    ConfiguredValueTask,
    /// Take the result of a configured `ValueTask<T>`.
    ConfiguredValueTaskOfT,
    /// Ask the awaiter for notification through OnCompleted.
    AwaitAwaiter,
    /// Ask the awaiter for notification through UnsafeOnCompleted.
    UnsafeAwaitAwaiter,
}

impl Helper {
    /// Whether the helper itself produces a result on the evaluation stack.
    pub fn returns_value(self) -> bool {
        matches!(
            self,
            Self::TaskOfT
                | Self::ValueTaskOfT
                | Self::ConfiguredTaskOfT
                | Self::ConfiguredValueTaskOfT
        )
    }

    fn constraint(self) -> Option<&'static str> {
        match self {
            Self::AwaitAwaiter => Some(NOTIFY),
            Self::UnsafeAwaitAwaiter => Some(CRITICAL),
            _ => None,
        }
    }

    /// The overload to name in a diagnostic.
    pub fn signature(self) -> &'static str {
        match self {
            Self::Task => "AsyncHelpers.Await(Task)",
            Self::TaskOfT => "AsyncHelpers.Await<T>(Task<T>)",
            Self::ValueTask => "AsyncHelpers.Await(ValueTask)",
            Self::ValueTaskOfT => "AsyncHelpers.Await<T>(ValueTask<T>)",
            Self::ConfiguredTask => "AsyncHelpers.Await(ConfiguredTaskAwaitable)",
            Self::ConfiguredTaskOfT => "AsyncHelpers.Await<T>(ConfiguredTaskAwaitable<T>)",
            Self::ConfiguredValueTask => "AsyncHelpers.Await(ConfiguredValueTaskAwaitable)",
            Self::ConfiguredValueTaskOfT => {
                "AsyncHelpers.Await<T>(ConfiguredValueTaskAwaitable<T>)"
            }
            Self::AwaitAwaiter => "AsyncHelpers.AwaitAwaiter<T>(T)",
            Self::UnsafeAwaitAwaiter => "AsyncHelpers.UnsafeAwaitAwaiter<T>(T)",
        }
    }
}

pub(super) struct Scope<'a, 'p> {
    pub assembly: &'a Assembly<'p>,
    core: Option<&'a Assembly<'p>>,
    references: &'a [&'a Assembly<'p>],
    local_core: bool,
}

type Check<T> = Result<T, &'static str>;

fn suspension_name(name: &str) -> bool {
    matches!(name, "Await" | "AwaitAwaiter" | "UnsafeAwaitAwaiter")
}

fn named(a: &Assembly<'_>, t: Token, namespace: &str, name: &str) -> bool {
    a.type_token_name(t) == Some(TypeName { namespace, name })
}

fn definition_token(ty: &SigType) -> Option<Token> {
    match ty {
        SigType::Class(t) | SigType::ValueType(t) => Some(*t),
        SigType::GenericInst { definition, .. } => definition_token(definition),
        _ => None,
    }
}

impl<'a, 'p> Scope<'a, 'p> {
    pub fn new(
        assembly: &'a Assembly<'p>,
        core: Option<&'a Assembly<'p>>,
        references: &'a [&'a Assembly<'p>],
    ) -> Self {
        let local_core =
            core.is_some_and(|c| core::ptr::eq(c, assembly)) && assembly.is_core_library();
        Self {
            assembly,
            core,
            references,
            local_core,
        }
    }

    // TypeRef.ResolutionScope is part of the identity (II.22.38). A similarly
    // named user type, including a nested type, cannot declare an intrinsic.
    fn in_core(&self, t: Token) -> Check<bool> {
        let a = self.assembly;
        if t.table() == table::TYPE_DEF {
            return Ok(self.local_core && a.type_def(t.row()).is_some_and(|d| !d.is_nested()));
        }
        if t.table() != table::TYPE_REF {
            return Ok(false);
        }
        let scope = a.type_ref(t.row()).ok_or(BAD_SCOPE)?.resolution_scope();
        if scope.table() != table::ASSEMBLY_REF {
            return Ok(false);
        }
        let r = a.assembly_ref(scope.row()).ok_or(BAD_SCOPE)?;
        let name = r.name().ok_or(BAD_SCOPE)?;
        let key = r.public_key_or_token();
        let row = a
            .tables()
            .row(table::ASSEMBLY_REF, scope.row())
            .ok_or(BAD_SCOPE)?;
        let neutral = row.raw(7) == 0;
        let expected = match name {
            "System.Runtime" => [0xb0, 0x3f, 0x5f, 0x7f, 0x11, 0xd5, 0x0a, 0x3a],
            "System.Private.CoreLib" => [0x7c, 0xec, 0x85, 0xd7, 0xbe, 0xa7, 0x79, 0x8e],
            _ => {
                let Some(core) = self.core.filter(|c| c.assembly_name() == Some(name)) else {
                    return Ok(false);
                };
                if core.is_core_library()
                    && core.assembly_version() == r.version()
                    && key == core.assembly_public_key()
                    && neutral
                    && core.assembly_culture().is_none()
                    && core.type_of_full_name(a, t).is_some()
                {
                    return Ok(true);
                }
                return Err(BAD_SCOPE);
            }
        };
        if neutral && key == expected && r.flags() & 1 == 0 && r.version().0 >= 11 {
            Ok(true)
        } else {
            Err(BAD_SCOPE)
        }
    }

    pub(super) fn shape(&self, ty: &SigType) -> Check<(Helper, Option<SigType>)> {
        let (base, arg) = match ty {
            SigType::GenericInst {
                definition,
                arguments,
            } if arguments.len() == 1 => (definition.as_ref(), Some(arguments[0].clone())),
            _ => (ty, None),
        };
        let (token, value) = match base {
            SigType::Class(t) => (*t, false),
            SigType::ValueType(t) => (*t, true),
            _ => return Err(BAD_SIGNATURE),
        };
        let name = self.assembly.type_token_name(token).ok_or(BAD_SIGNATURE)?;
        let helper = match (name.namespace, name.name, value, arg.is_some()) {
            (TASKS, "Task", false, false) => Helper::Task,
            (TASKS, "Task`1", false, true) => Helper::TaskOfT,
            (TASKS, "ValueTask", true, false) => Helper::ValueTask,
            (TASKS, "ValueTask`1", true, true) => Helper::ValueTaskOfT,
            (SERVICES, "ConfiguredTaskAwaitable", true, false) => Helper::ConfiguredTask,
            (SERVICES, "ConfiguredTaskAwaitable`1", true, true) => Helper::ConfiguredTaskOfT,
            (SERVICES, "ConfiguredValueTaskAwaitable", true, false) => Helper::ConfiguredValueTask,
            (SERVICES, "ConfiguredValueTaskAwaitable`1", true, true) => {
                Helper::ConfiguredValueTaskOfT
            }
            _ => return Err(BAD_SIGNATURE),
        };
        if !self.in_core(token)? {
            return Err(BAD_SCOPE);
        }
        Ok((helper, arg))
    }

    fn signature(&self, name: &str, blob: &[u8]) -> Check<Helper> {
        let mut reader = Reader::new(blob);
        let generic = match reader.read_u8().ok() {
            Some(0) => false,
            Some(calling::GENERIC) if reader.read_compressed_u32() == Ok(1) => true,
            _ => return Err(BAD_SIGNATURE),
        };
        if reader.read_compressed_u32() != Ok(1) {
            return Err(BAD_SIGNATURE);
        }
        let result = read_type(&mut reader).map_err(|_| BAD_SIGNATURE)?;
        let input = read_type(&mut reader).map_err(|_| BAD_SIGNATURE)?;
        if !reader.is_empty()
            || !crate::parse_method(blob).is_ok_and(|sig| sig.required_modifiers.is_empty())
        {
            return Err(BAD_SIGNATURE);
        }
        let parameter = SigType::MVar(0);
        if name == "Await" {
            let (helper, arg) = self.shape(&input)?;
            let expected = if generic {
                SigType::MVar(0)
            } else {
                SigType::Void
            };
            if arg == generic.then_some(parameter) && result == expected {
                return Ok(helper);
            }
        } else if generic && input == parameter && result == SigType::Void {
            match name {
                "AwaitAwaiter" => return Ok(Helper::AwaitAwaiter),
                "UnsafeAwaitAwaiter" => return Ok(Helper::UnsafeAwaitAwaiter),
                _ => {}
            }
        }
        Err(BAD_SIGNATURE)
    }

    fn reference(&self, token: Token) -> Option<Check<Helper>> {
        if token.table() != table::MEMBER_REF {
            return None;
        }
        let member = self.assembly.member_ref(token.row())?;
        let name = member.name().filter(|n| suspension_name(n))?;
        let owner = member.parent();
        if !named(self.assembly, owner, SERVICES, "AsyncHelpers") {
            return None;
        }
        match self.in_core(owner) {
            Ok(false) => None,
            Err(e) => Some(Err(e)),
            Ok(true) => Some(self.signature(name, member.signature_blob())),
        }
    }

    pub fn helpers(&self) -> Result<BTreeMap<Token, Check<Helper>>, String> {
        let a = self.assembly;
        let mut helpers = BTreeMap::new();
        if self.local_core {
            for (t, h) in core_helpers(a)? {
                helpers.insert(t, Ok(h));
            }
        }
        for row in 1..=a.tables().row_count(table::MEMBER_REF) {
            let token = Token::new(table::MEMBER_REF, row);
            if let Some(check) = self.reference(token) {
                helpers.insert(token, check);
            }
        }
        Ok(helpers)
    }

    pub fn definition(&self, ty: TypeDef<'p>, m: Method<'p>) -> Check<AsyncMethod> {
        // ECMA-335 II.23.1.10-11. A synchronized method would hold a
        // monitor across a possible return to its caller.
        if m.impl_flags() & 0x20 != 0 {
            return Err("Synchronized is invalid on a marked method");
        }
        if m.impl_flags() & (0x1000 | 0x10 | 0x04 | 0x03) != 0
            || m.flags() & 0x2000 != 0
            || m.is_abstract()
            || m.rva() == 0
        {
            return Err("a marked method needs a managed IL body");
        }
        let sig = m.signature().ok_or("invalid method signature")?;
        if sig.is_vararg || sig.sentinel_index.is_some() {
            return Err("a marked method cannot use varargs");
        }
        if sig.explicit_this
            || sig.has_this == m.is_static()
            || m.signature_blob()[0] & calling::CONVENTION_MASK != 0
        {
            return Err("invalid marked calling convention");
        }
        let bad = "a marked return must be Task, Task<T>, ValueTask or ValueTask<T>";
        let (kind, result) = self
            .shape(&sig.return_type)
            .map_err(|e| if e == BAD_SCOPE { e } else { bad })?;
        let value_task = match kind {
            Helper::Task | Helper::TaskOfT => false,
            Helper::ValueTask | Helper::ValueTaskOfT => true,
            _ => return Err(bad),
        };
        if result
            .as_ref()
            .is_some_and(|t| !self.valid_argument(ty, m, t))
        {
            return Err("invalid task return type argument");
        }
        let mut arguments = sig.parameters;
        if sig.has_this {
            let receiver = if ty.is_value_type() {
                SigType::ByRef(Box::new(SigType::ValueType(ty.token())))
            } else {
                SigType::Class(ty.token())
            };
            arguments.insert(0, receiver);
        }
        Ok(AsyncMethod {
            method: m.token(),
            return_type: sig.return_type,
            result,
            value_task,
            arguments,
            locals: m.local_variable_slots(),
            sites: Vec::new(),
        })
    }

    // A MethodSpec can use either enclosing parameter space. The owner
    // and number together identify a GenericParam (ECMA-335 II.22.20).
    fn valid_argument(&self, ty: TypeDef<'p>, m: Method<'p>, t: &SigType) -> bool {
        match t {
            SigType::Void => false,
            SigType::Var(i) | SigType::MVar(i) => {
                let owner = if matches!(t, SigType::MVar(_)) {
                    (m.rid() << 1) | 1
                } else {
                    ty.token().row() << 1
                };
                self.assembly
                    .generic_params()
                    .any(|(number, _, parent, _)| parent == owner && number == *i)
            }
            SigType::SzArray(t) | SigType::Array { element: t, .. } => {
                self.valid_argument(ty, m, t)
            }
            SigType::GenericInst {
                definition,
                arguments,
            } => {
                self.valid_argument(ty, m, definition)
                    && arguments.iter().all(|arg| self.valid_argument(ty, m, arg))
            }
            SigType::ValueType(token) | SigType::Class(token) => {
                self.assembly.type_token_name(*token).is_some() && !self.stack_only(t)
            }
            _ => !self.stack_only(t),
        }
    }

    pub fn argument(
        &self,
        ty: TypeDef<'p>,
        m: Method<'p>,
        target: Token,
        helper: Helper,
    ) -> Check<Option<SigType>> {
        let generic = helper.returns_value() || helper.constraint().is_some();
        let bad = "invalid AsyncHelpers generic argument";
        if !generic {
            return if target.table() == table::METHOD_SPEC {
                Err(bad)
            } else {
                Ok(None)
            };
        }
        let row = self
            .assembly
            .tables()
            .row(table::METHOD_SPEC, target.row())
            .filter(|_| target.table() == table::METHOD_SPEC)
            .ok_or(bad)?;
        let blob = self
            .assembly
            .image()
            .blob()
            .get(row.raw(1))
            .map_err(|_| bad)?;
        let mut reader = Reader::new(blob);
        if reader.read_u8() != Ok(calling::GENERICINST) || reader.read_compressed_u32() != Ok(1) {
            return Err(bad);
        }
        let arg = read_type(&mut reader).map_err(|_| bad)?;
        if !reader.is_empty() || !self.valid_argument(ty, m, &arg) {
            return Err(bad);
        }
        if let Some(name) = helper.constraint() {
            let owner = match arg {
                SigType::MVar(i) => Some(((m.rid() << 1) | 1, i)),
                SigType::Var(i) => Some((ty.token().row() << 1, i)),
                _ => None,
            };
            let ok = if let Some(key) = owner {
                self.assembly
                    .generic_param_constraints()
                    .get(&key)
                    .is_some_and(|(_, bounds)| bounds.iter().any(|&t| self.notifies(t, name, 0)))
            } else {
                definition_token(&arg).is_some_and(|t| self.notifies(t, name, 0))
            };
            if !ok {
                return Err(if name == NOTIFY {
                    "awaiter must implement INotifyCompletion"
                } else {
                    "awaiter must implement ICriticalNotifyCompletion"
                });
            }
        }
        Ok(Some(arg))
    }

    pub(super) fn resolve(&self, t: Token) -> Option<(&'a Assembly<'p>, TypeDef<'p>)> {
        if t.table() == table::TYPE_DEF {
            return Some((self.assembly, self.assembly.type_def(t.row())?));
        }
        let scope = self.assembly.assembly_of_type_ref(t)?;
        let a = self
            .references
            .iter()
            .copied()
            .find(|a| a.assembly_name() == Some(scope))?;
        Some((a, a.type_of_full_name(self.assembly, t)?))
    }

    fn notifies(&self, t: Token, required: &str, depth: usize) -> bool {
        if depth > 32 {
            return false;
        }
        let a = self.assembly;
        if t.table() == table::TYPE_SPEC {
            return a
                .type_spec_signature(t)
                .and_then(|s| definition_token(&s))
                .is_some_and(|token| self.notifies(token, required, depth + 1));
        }
        if self.in_core(t) == Ok(true)
            && let Some(name) = a.type_token_name(t)
            && name.namespace == SERVICES
            && (name.name == required
                || name.name == CRITICAL
                || matches!(
                    name.name,
                    "TaskAwaiter" | "TaskAwaiter`1" | "ValueTaskAwaiter" | "ValueTaskAwaiter`1"
                ))
        {
            return true;
        }
        if t.table() == table::TYPE_REF
            && let Some(r) = a.type_ref(t.row())
            && named(a, t, "", "YieldAwaiter")
            && named(a, r.resolution_scope(), SERVICES, "YieldAwaitable")
            && self.in_core(r.resolution_scope()) == Ok(true)
        {
            return true;
        }
        let Some((source, def)) = self.resolve(t) else {
            return false;
        };
        let scope = Scope::new(source, self.core, self.references);
        def.interfaces()
            .any(|i| scope.notifies(i, required, depth + 1))
            || !def.extends().is_nil() && scope.notifies(def.extends(), required, depth + 1)
    }

    pub fn stack_only(&self, ty: &SigType) -> bool {
        match ty {
            SigType::ByRef(_) | SigType::TypedByRef | SigType::Pointer(_) => true,
            SigType::GenericInst {
                definition,
                arguments,
            } => self.stack_only(definition) || arguments.iter().any(|arg| self.stack_only(arg)),
            SigType::ValueType(t) => {
                let a = self.assembly;
                (self.in_core(*t) == Ok(true)
                    && (named(a, *t, "System", "Span`1")
                        || named(a, *t, "System", "ReadOnlySpan`1")))
                    || self.resolve(*t).is_some_and(|(source, def)| {
                        source.has_attribute(def.token(), SERVICES, "IsByRefLikeAttribute")
                    })
            }
            _ => false,
        }
    }
}

/// Identify a suspension helper by its open MemberRef after validating
/// the enclosing method with [`super::decode`]. A loader can then distinguish
/// a runtime operation from an unresolved managed call (draft I.8.4.5).
pub fn helper_reference(
    assembly: &Assembly<'_>,
    core: Option<&Assembly<'_>>,
    token: Token,
) -> Option<Helper> {
    Scope::new(assembly, core, &[]).reference(token)?.ok()
}

/// Read the helper declarations of the designated core library. Reference
/// assemblies need no implementation flags. The two entry point wrappers
/// are ordinary methods, with no suspension semantics of their own.
pub fn core_helpers(core: &Assembly<'_>) -> Result<Vec<(Token, Helper)>, String> {
    let mut entries = Vec::new();
    let Some(ty) = core.find_type(SERVICES, "AsyncHelpers") else {
        return Ok(entries);
    };
    let flags = type_attr::ABSTRACT | type_attr::SEALED;
    if !core.is_core_library()
        || core.assembly_refs().next().is_some()
        || !ty.is_public()
        || ty.flags() & flags != flags
    {
        return Err("AsyncHelpers must be a public static type in the core library".into());
    }
    let scope = Scope::new(core, Some(core), &[]);
    let bounds = core.generic_param_constraints();
    for m in ty.methods() {
        let Some(name) = m.name().filter(|n| suspension_name(n)) else {
            continue;
        };
        let bad = || format!("AsyncHelpers::{name}: {BAD_SIGNATURE} or generic constraints");
        let helper = scope
            .signature(name, m.signature_blob())
            .map_err(|_| bad())?;
        if !m.is_static()
            || m.flags() & method_attr::ACCESS_MASK != method_attr::PUBLIC
            || entries.iter().any(|&(_, h)| h == helper)
        {
            return Err(bad());
        }
        let key = (m.rid() << 1) | 1;
        let expected = helper.constraint();
        if helper.returns_value() || expected.is_some() {
            let Some((flags, tokens)) = bounds.get(&(key, 0)) else {
                return Err(bad());
            };
            if *flags != 0
                || match expected {
                    Some(n) => tokens.len() != 1 || !named(core, tokens[0], SERVICES, n),
                    None => !tokens.is_empty(),
                }
            {
                return Err(bad());
            }
        }
        entries.push((m.token(), helper));
    }
    Ok(entries)
}
