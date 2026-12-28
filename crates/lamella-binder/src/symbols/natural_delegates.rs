//! Share an anonymous delegate definition across matching signatures
//! (C# 10 proposal, Lambda improvements, Delegate types).

use super::*;
use alloc::format;
use core::cell::RefCell;

/// A pointer must appear directly in the signature (C# 10 proposal,
/// Lambda improvements, Delegate types). In that case we keep the other
/// concrete types too. Otherwise each parameter and each non-void result
/// occupies its own generic slot.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    Slot,
    Fixed(TypeSymbol),
    Array(Box<Part>),
}

impl Part {
    fn split(ty: TypeSymbol, arguments: &mut Vec<TypeSymbol>, captures: Option<&Captures>) -> Self {
        if let Some(captures) = captures {
            Self::Fixed(captures.apply(&ty))
        } else if ty.is_void() {
            Self::Fixed(ty)
        } else {
            arguments.push(ty);
            Self::Slot
        }
    }

    fn open(&self, info: &mut TypeInfo, result: bool, captures: &Captures) -> TypeSymbol {
        match self {
            Self::Fixed(ty) => captures.apply(ty),
            Self::Array(element) => element.open(info, false, captures).into_array(1),
            Self::Slot => {
                let position = info.type_parameters.len() as u32;
                let parameter = TypeParameterSymbol {
                    owner: TypeParameterOwner::SourceType(info.name.clone()),
                    position,
                    name: if result { "TResult".into() } else { format!("T{}", position + 1).into() },
                };
                let ty = parameter.as_type();
                info.type_parameters.push(parameter);
                info.type_parameter_constraints.push(TypeParameterConstraints::default());
                ty
            }
        }
    }
}

// A pointer signature can still mention enclosing type parameters. Give
// them positions independent of their source declarations so that two
// methods can share a definition. When the delegate gets its name, rebind
// those positions to the delegate's own parameters.
#[derive(Default)]
struct Captures {
    parameters: Vec<TypeParameterSymbol>,
    arguments: Vec<TypeSymbol>,
}

impl Captures {
    fn slots(owner: &str, count: usize) -> Vec<TypeParameterSymbol> {
        (0..count).map(|i| TypeParameterSymbol {
            owner: TypeParameterOwner::SourceType(owner.into()),
            position: i as u32,
            name: format!("T{}", i + 1).into(),
        }).collect()
    }

    fn collect(ty: &TypeSymbol, parameters: &mut Vec<TypeParameterSymbol>) {
        match ty {
            TypeSymbol::Parameter(p) if !parameters.contains(p) => parameters.push((**p).clone()),
            TypeSymbol::Array { element, .. } | TypeSymbol::Pointer(element) | TypeSymbol::ByRef(element) => {
                Self::collect(element, parameters);
            }
            TypeSymbol::Instantiation { arguments, .. } => {
                for argument in arguments.iter() {
                    Self::collect(argument, parameters);
                }
            }
            _ => {}
        }
    }

    fn for_signature(inputs: &[TypeSymbol], result: &TypeSymbol) -> Option<Self> {
        let types = inputs.iter().chain(core::iter::once(result));
        if !types.clone().any(|ty| matches!(ty, TypeSymbol::Pointer(_))
            || matches!(ty, TypeSymbol::ByRef(t) if matches!(**t, TypeSymbol::Pointer(_))))
        {
            return None;
        }
        let mut parameters = Vec::new();
        for ty in types {
            Self::collect(ty, &mut parameters);
        }
        parameters.sort_by(|a, b| (&a.owner, a.position).cmp(&(&b.owner, b.position)));
        let slots = Self::slots("<>f__Signature", parameters.len());
        Some(Self { parameters, arguments: slots.iter().map(TypeParameterSymbol::as_type).collect() })
    }

    fn for_definition(info: &mut TypeInfo, count: usize) -> Self {
        info.type_parameters = Self::slots(&info.name, count);
        info.type_parameter_constraints.resize_with(count, TypeParameterConstraints::default);
        Self {
            parameters: Self::slots("<>f__Signature", count),
            arguments: info.type_parameters.iter().map(TypeParameterSymbol::as_type).collect(),
        }
    }

    fn apply(&self, ty: &TypeSymbol) -> TypeSymbol {
        substitute(ty, &self.parameters, &self.arguments)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Input {
    mode: ParameterMode,
    part: Part,
    default: Option<DefaultLiteral>,
    storage: Option<SpecialType>,
}

impl Input {
    fn new(
        model: &Model,
        ty: TypeSymbol,
        mode: ParameterMode,
        parameter: Option<&ParameterInfo>,
        array: bool,
        split: &mut impl FnMut(TypeSymbol) -> Part,
    ) -> Self {
        let ty = match ty {
            TypeSymbol::ByRef(ty) => *ty,
            ty => ty,
        };
        let default = parameter.and_then(|p| Some(DefaultLiteral {
            value: p.default.clone()?,
            ty: p.default_type,
        }));
        // The open definition has a type parameter in this position.
        // Save the representation of the constant before opening the type.
        let storage = default.as_ref().and_then(|literal| {
            if matches!(literal.value, Literal::Null) {
                return None;
            }
            let ty = crate::nullable_underlying(&ty).unwrap_or(&ty);
            literal.ty.or_else(|| match ty {
                TypeSymbol::Special(special) => Some(*special),
                _ => model.enum_underlying(ty),
            })
        });
        let part = match ty {
            TypeSymbol::Array { element, rank: 1 } if array => {
                Part::Array(Box::new(split(*element)))
            }
            _ => split(ty),
        };
        Self { mode, part, default, storage }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Signature {
    parameters: Vec<Input>,
    is_params: bool,
    result: Part,
    has_pointer: bool,
}

impl Signature {
    // For a signature made entirely of slots, the return kind, arity and
    // parameter modes identify the definition. Defaults, parameter arrays
    // and fixed types need separate numbered definitions.
    fn signature_name(&self) -> Option<Box<str>> {
        let returns = match &self.result {
            Part::Slot => true,
            Part::Fixed(ty) if ty.is_void() => false,
            _ => return None,
        };
        if self.is_params || self.parameters.iter().any(|p| p.default.is_some() || p.part != Part::Slot) {
            return None;
        }
        let prefix = if returns { "<>F" } else { "<>A" };
        if self.parameters.iter().all(|p| p.mode == ParameterMode::Value) {
            return Some(prefix.into());
        }

        // Each slot, including a result, occupies three bits. Write the
        // lowest word first and keep the high word even when it is zero.
        let bits = 3 * (self.parameters.len() + usize::from(returns));
        let mut words = alloc::vec![0u64; bits.div_ceil(64)];
        for (index, input) in self.parameters.iter().enumerate() {
            let mode: u64 = match input.mode {
                ParameterMode::Value => continue,
                ParameterMode::Ref => 1,
                ParameterMode::Out => 2,
                ParameterMode::In => 3,
            };
            let word = index * 3 / 64;
            let shift = index * 3 % 64;
            words[word] |= mode << shift;
            if shift > 61 {
                words[word + 1] |= mode >> (64 - shift);
            }
        }
        let mask = words.iter().map(|w| format!("{w:08x}")).collect::<Vec<_>>().join(",");
        Some(format!("{prefix}{{{mask}}}").into())
    }
}

/// A generated delegate with its open invocation signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NaturalDelegate {
    name: Box<str>,
    arity: usize,
    signature: Signature,
}

impl NaturalDelegate {
    /// The unqualified name of the type definition, including its arity.
    pub fn metadata_name(&self) -> String {
        metadata_type_name(&self.name, self.arity)
    }

    /// Return the primitive type used to encode a non-null default.
    pub fn default_storage(&self, index: usize) -> Option<SpecialType> {
        self.signature.parameters.get(index)?.storage
    }

    /// A pointer signature uses only the type parameters in scope at
    /// the declaration. Its slots cannot take byref-like arguments.
    pub fn has_pointer(&self) -> bool {
        self.signature.has_pointer
    }

    /// Build the same declaration for overload resolution and emission.
    pub fn type_info(&self) -> TypeInfo {
        let mut info = TypeInfo::new("", &self.metadata_name(), TypeKind::Delegate);
        info.accessibility = Accessibility::Internal;
        info.is_sealed = true;
        let base = TypeSymbol::Named(["System", "MulticastDelegate"].map(Box::from).into());
        info.base = Some(base.clone());
        info.bases.push(base);
        let mut invoke = MethodSymbol {
            name: "Invoke".into(),
            is_params: self.signature.is_params,
            ..implicit_constructor()
        };
        let parameters = &self.signature.parameters;
        let captures = if self.has_pointer() {
            Captures::for_definition(&mut info, self.arity)
        } else {
            Captures::default()
        };
        for (index, input) in parameters.iter().enumerate() {
            let name = if parameters.len() == 1 {
                "arg".into()
            } else {
                format!("arg{}", index + 1).into()
            };
            let ty = input.part.open(&mut info, false, &captures);
            invoke.parameters.push(if input.mode == ParameterMode::Value {
                ty
            } else {
                TypeSymbol::ByRef(Box::new(ty))
            });
            let mut parameter = ParameterInfo::required(name, input.mode);
            if let Some(default) = &input.default {
                parameter.default = Some(default.value.clone());
                parameter.default_type = default.ty;
            }
            invoke.parameter_info.push(parameter);
        }
        invoke.return_type = self.signature.result.open(&mut info, true, &captures);
        info.methods.push(invoke);
        info
    }

    fn construct(&self, arguments: Vec<TypeSymbol>) -> TypeSymbol {
        let definition = Box::new([self.name.clone()]);
        if arguments.is_empty() {
            TypeSymbol::Named(definition)
        } else {
            TypeSymbol::Instantiation { definition, arguments: arguments.into() }
        }
    }
}

fn delegates(model: &Model) -> impl Iterator<Item = &NaturalDelegate> {
    model.generated_types().iter().filter_map(|definition| match definition {
        GeneratedDefinition::Delegate(shape) => Some(shape),
        _ => None,
    })
}

/// A trial can keep a type in its conversion cache after the binder
/// leaves the trial. Keep the description here until a real conversion
/// needs the definition in the model.
#[derive(Debug, Default)]
pub(crate) struct DelegateTrials {
    shapes: RefCell<Vec<NaturalDelegate>>,
    pub(crate) probing: bool,
}

impl DelegateTrials {
    pub(crate) fn intern(
        &self,
        model: &Model,
        parameters: Vec<TypeSymbol>,
        modes: Vec<ParameterMode>,
        result: TypeSymbol,
        options: Option<(&[ParameterInfo], bool)>,
    ) -> TypeSymbol {
        let captures = Captures::for_signature(&parameters, &result);
        let mut arguments = Vec::new();
        let mut split = |ty| Part::split(ty, &mut arguments, captures.as_ref());
        let (details, is_params) = options.unwrap_or_default();
        let count = parameters.len();
        let parameters = modes.into_iter().zip(parameters).enumerate()
            .map(|(i, (mode, ty))| {
                let array = is_params && i + 1 == count;
                Input::new(model, ty, mode, details.get(i), array, &mut split)
            })
            .collect();
        let signature = Signature { parameters, is_params, result: split(result), has_pointer: captures.is_some() };
        if let Some(captures) = captures {
            arguments = captures.parameters.iter().map(TypeParameterSymbol::as_type).collect();
        }
        let mut shapes = self.shapes.borrow_mut();
        if let Some(shape) = shapes.iter().chain(delegates(model)).find(|s| s.signature == signature) {
            return shape.construct(arguments);
        }
        // Overload resolution can try a conversion long before it needs
        // the delegate, or discard it entirely. Keep a stable local name
        // for cached conversions and number only published definitions.
        let name = signature.signature_name()
            .unwrap_or_else(|| format!("<>f__TrialDelegate{}", shapes.len()).into());
        let shape = NaturalDelegate { name, arity: arguments.len(), signature };
        let ty = shape.construct(arguments);
        shapes.push(shape);
        ty
    }

    fn lookup<R>(&self, ty: &TypeSymbol, found: impl FnOnce(&NaturalDelegate, &[TypeSymbol]) -> R) -> Option<R> {
        let (definition, arguments): (_, &[TypeSymbol]) = match ty {
            TypeSymbol::Named(parts) => (parts, &[]),
            TypeSymbol::Instantiation { definition, arguments } => (definition, arguments),
            _ => return None,
        };
        let [name] = definition.as_ref() else { return None };
        if !name.starts_with("<>") {
            return None;
        }
        let shapes = self.shapes.borrow();
        let shape = shapes.iter().find(|s| s.name == *name && s.arity == arguments.len())?;
        Some(found(shape, arguments))
    }

    pub(crate) fn info(&self, ty: &TypeSymbol) -> Option<Cow<'static, TypeInfo>> {
        self.lookup(ty, |shape, args| shape.type_info().instantiate(args).map(Cow::Owned))?
    }

    pub(crate) fn publish(&self, model: &mut Model, ty: &TypeSymbol) {
        if self.probing || self.shapes.borrow().is_empty() {
            return;
        }
        // A function that returns a method group can use the inferred
        // delegate as a type argument of its own result.
        if let TypeSymbol::Instantiation { arguments, .. } = ty {
            for argument in arguments {
                self.publish(model, argument);
            }
        }
        self.lookup(ty, |shape, _| {
            if delegates(model).any(|s| s.signature == shape.signature) {
                return;
            }
            model.insert(shape.type_info());
            // The emitter binds the bodies again with these definitions
            // installed in a fresh model.
            let mut definition = shape.clone();
            if definition.name.starts_with("<>f__TrialDelegate") {
                let index = delegates(model).filter(|s| s.name.starts_with("<>f__AnonymousDelegate")).count();
                definition.name = format!("<>f__AnonymousDelegate{index}").into();
            }
            model.generated.push(GeneratedDefinition::Delegate(definition));
        });
    }
}
