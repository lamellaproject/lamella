# C# language support

This page lists every named feature of the C# language, by the version of C# that introduced it, and how
much of each one Lamella's C# compiler supports. It is regenerated from the compiler's measurements
for every release, so a feature moves from "not yet" to "in progress" to "complete" here as it lands.

Lamella's C# compiler, `lcsc`, against every named feature of C# 1.0 through C# 15.0:
439 features, of which 214 are complete, 32 require more tests, 45 are in progress, 3 are not yet supported and 145 have no tests yet.

**No C# version is complete yet.** C# 1.0 has 157 of its 169 features complete. Each of
the others is listed below with the share of its conformance tests that pass.

## How each feature is measured

A feature's status comes from the conformance suite:

- **Complete:** every suite test that belongs to the feature passes, and those tests show the whole feature.
- **More tests required:** every current suite test that belongs to the feature passes, but the suite needs
  more tests to show the whole feature.
- **In progress:** some of them pass.
- **Not yet:** none of them passes.
- **No tests yet:** no suite test checks the feature at its language version yet.

The suite tests passed column gives the count and the share: for example, "19 of 20, 95%", or "20 of 20,
100%" for a complete feature. It is empty for a feature with no tests yet.

The conformance suite is [ecma-334-conformance-tests](https://github.com/lamellaproject/ecma-334-conformance-tests).
It holds small programs that each check one rule of the C# language:

- Most compile and run, and must print the right result.
- The rest must be rejected by the compiler.

A test belongs to a feature when the rule it checks is in the feature's clause of the ECMA-334 standard,
7th edition, or, for C# 8 and later, in the feature's language proposal.

The specification column cites ECMA-334's 2nd edition for C# 1.0, its 4th for C# 2.0,
its 5th for C# 5.0 and its 6th for C# 6.0.
It identifies features those editions do not specify, implementation-defined rules and informative text.
ECMA-334's latest edition is the 7th (C# 7.3); tests for later versions follow their language proposals
and cover only part of their features, so the summary shows "suite tests pending" for C# 8.0 and later.

Each feature is scored at its own language version, counting only the tests that version can express. For
example, a C# 2.0 feature is scored at `/langversion:2`.

The results on this page:

- **Suite:** `ecma-334-conformance-tests` commit `17d6039c1f8eaf086a2895c0e5b9a7726858847b`.
- **Compiler:** `lcsc` at public commit `ed9b6be7151775d58c27f03f180965d7f0723aaf`.
- **Runs:** 2026-12-28, at C# 1, C# 2, C# 3, C# 4, C# 5, C# 6, C# 7, C# 7.1, C# 7.2, C# 7.3, C# 8, C# 9, C# 10 and C# 11.
- **Platform:** the suite's programs run on .NET (Windows x64, .NET 11.0.0).

The .NET harness could not execute 73 test/language-level pairs; those pairs are excluded.
Compiler feature refusals count as failures.

Running on a microcontroller, through Lamella's interpreter or its ahead-of-time compiler, is measured
separately.

The suite was not run at C# 12.0 or later, so every feature of those versions has no tests yet.

## Summary

| C# version | features | complete | in progress | not yet | no tests yet | new suite tests passed | all suite tests passed |
|---|---:|---:|---:|---:|---:|---|---|
| [C# 1.0](#c-10) | 169 | 157 | 8 | 0 | 4 | 5,970 of 5,984, 99% | 5,970 of 5,984, 99% |
| [C# 2.0](#c-20) | 38 | 15 | 15 | 0 | 8 | 4,009 of 4,022, 99% | 9,894 of 9,917, 99% |
| [C# 3.0](#c-30) | 11 | 3 | 7 | 1 | 0 | 1,466 of 1,578, 92% | 11,111 of 11,256, 98% |
| [C# 4.0](#c-40) | 4 | 1 | 3 | 0 | 0 | 97 of 239, 40% | 11,223 of 11,495, 97% |
| [C# 5.0](#c-50) | 2 | 0 | 2 | 0 | 0 | 67 of 73, 91% | 11,378 of 11,524, 98% |
| [C# 6.0](#c-60) | 18 | 7 | 8 | 0 | 3 | 99 of 114, 86% | 11,501 of 11,662, 98% |
| [C# 7.0](#c-70) | 19 | 9 | 10 | 0 | 0 | 371 of 383, 96% | 11,870 of 12,036, 98% |
| [C# 7.1](#c-71) | 4 | 2 | 2 | 0 | 0 | 16 of 18, 88% | 11,886 of 12,054, 98% |
| [C# 7.2](#c-72) | 11 | 8 | 3 | 0 | 0 | 157 of 160, 98% | 12,043 of 12,214, 98% |
| [C# 7.3](#c-73) | 12 | 3 | 9 | 0 | 0 | 62 of 66, 93% | 12,105 of 12,280, 98% |
| [C# 8.0](#c-80) | 30 | 5 | 0 | 0 | 25 | suite tests pending | suite tests pending |
| [C# 9.0](#c-90) | 25 | 2 | 3 | 0 | 20 | suite tests pending | suite tests pending |
| [C# 10.0](#c-100) | 21 | 2 | 2 | 0 | 17 | suite tests pending | suite tests pending |
| [C# 11.0](#c-110) | 22 | 0 | 5 | 2 | 15 | suite tests pending | suite tests pending |
| [C# 12.0](#c-120) | 12 | 0 | 0 | 0 | 12 | suite tests pending | suite tests pending |
| [C# 13.0](#c-130) | 12 | 0 | 0 | 0 | 12 | suite tests pending | suite tests pending |
| [C# 14.0](#c-140) | 17 | 0 | 0 | 0 | 17 | suite tests pending | suite tests pending |
| [C# 15.0](#c-150) | 12 | 0 | 0 | 0 | 12 | suite tests pending | suite tests pending |

New suite tests are those that run at this version and at no earlier one. All suite tests are every test
that runs at this version, those of earlier versions included, whichever feature a test belongs to.

## C# 1.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Abstract classes | Complete | 17 of 17, 100% | Declare classes that cannot be instantiated directly. | ECMA-334 2nd edition, clause 17.1.1.1 |
| Abstract methods | Complete | 9 of 9, 100% | Require derived classes to provide method implementations. | ECMA-334 2nd edition, clause 17.5.6 |
| Access modifiers | Complete | 35 of 35, 100% | Control declared accessibility with public, protected, internal, private, and protected internal. | ECMA-334 2nd edition, clause 10.5.1 |
| Address-of operator | Complete | 9 of 9, 100% | Obtain a variable's address using & in unsafe code. | ECMA-334 2nd edition, clause 25.5.4 |
| Application entry point | Complete | 19 of 19, 100% | Start an executable with a permitted static Main signature. | ECMA-334 2nd edition, clause 10.1 |
| Arithmetic operators | Complete | 325 of 325, 100% | Add, subtract, multiply, divide, or calculate numeric remainders. | ECMA-334 2nd edition, clause 14.7 |
| Array covariance | Complete | 6 of 6, 100% | Convert reference-element arrays to compatible base-element array types. | ECMA-334 2nd edition, clause 19.5 |
| Array initializers | Complete | 15 of 15, 100% | Initialize array elements with a brace-delimited list. | ECMA-334 2nd edition, clause 19.6 |
| As operator | Complete | 5 of 5, 100% | Attempt a reference conversion, returning null when unsuccessful. | ECMA-334 2nd edition, clause 14.9.10 |
| Attribute targets | Complete | 32 of 32, 100% | Select the declaration or generated entity receiving an attribute. | ECMA-334 2nd edition, clause 24.2 |
| Attributes | Complete | 95 of 95, 100% | Attach metadata using positional and named attribute arguments. | ECMA-334 2nd edition, clauses 24.1.2, 24.2 |
| AttributeUsage attribute | More tests required | 1 of 1, 100% | Control permitted attribute targets, inheritance, and repeated application. | ECMA-334 2nd edition, clauses 24.1.1, 24.4.1 |
| Automatic memory management | Complete | 6 of 6, 100% | Allow the runtime to reclaim unreachable managed objects. | ECMA-334 2nd edition, clause 10.9 |
| Base access | Complete | 10 of 10, 100% | Access inherited implementations explicitly using base. | ECMA-334 2nd edition, clause 14.5.8 |
| Bitwise and logical operators | Complete | 41 of 41, 100% | Apply &, \|, or ^ to integral, enumeration, or Boolean operands. | ECMA-334 2nd edition, clause 14.10 |
| Bitwise complement operator | Complete | 4 of 4, 100% | Invert integral bits using ~. | ECMA-334 2nd edition, clause 14.6.4 |
| Blocks | Complete | 7 of 7, 100% | Group statements and local declarations into a lexical scope. | ECMA-334 2nd edition, clause 15.2 |
| Boolean literals | Complete | 1 of 1, 100% | Write true and false Boolean values. | ECMA-334 2nd edition, clause 9.4.4.1 |
| Boolean type | Complete | 4 of 4, 100% | Represent logical truth values using bool. | ECMA-334 2nd edition, clause 11.1.7 |
| Boxing conversions | Complete | 4 of 4, 100% | Wrap value-type values as object or interface references. | ECMA-334 2nd edition, clause 11.3.1 |
| Break statement | Complete | 6 of 6, 100% | Exit the nearest enclosing loop or switch. | ECMA-334 2nd edition, clause 15.9.1 |
| Cast expressions | Complete | 5 of 5, 100% | Request explicit conversions using a parenthesized target type. | ECMA-334 2nd edition, clause 14.6.6 |
| Character literals | Complete | 5 of 5, 100% | Write individual characters, including escaped characters. | ECMA-334 2nd edition, clause 9.4.4.4 |
| Character type | Complete | 32 of 32, 100% | Represent UTF-16 code units using char. | ECMA-334 2nd edition, clause 11.1.4 |
| Checked and unchecked expressions | Complete | 19 of 19, 100% | Control overflow checking for integral operations and conversions. | ECMA-334 2nd edition, clause 14.5.12 |
| Checked and unchecked statements | Complete | 4 of 4, 100% | Control integral overflow checking within a statement block. | ECMA-334 2nd edition, clause 15.11 |
| Class inheritance | Complete | 30 of 30, 100% | Derive a class from a base class and inherit members. | ECMA-334 2nd edition, clauses 17.1.2, 17.2.1 |
| Classes | Complete | 42 of 42, 100% | Declare reference types containing state and behavior. | ECMA-334 2nd edition, clause 17.1 |
| Comments | Complete | 14 of 14, 100% | Annotate source with single-line or delimited comments. | ECMA-334 2nd edition, clause 9.3.2 |
| Comparison operators | Complete | 151 of 151, 100% | Compare numeric or enumeration values using ordering operators. | ECMA-334 2nd edition, clauses 14.9.1, 14.9.2, 14.9.3, 14.9.5 |
| Compound assignment | Complete | 4 of 4, 100% | Combine an operation with assignment to its left operand. | ECMA-334 2nd edition, clause 14.13.2 |
| Conditional compilation directives | Complete | 11 of 11, 100% | Include source selectively using #if, #elif, #else, and #endif. | ECMA-334 2nd edition, clause 9.5.4 |
| Conditional compilation symbols | Complete | 10 of 10, 100% | Define or undefine symbols used by preprocessing conditions. | ECMA-334 2nd edition, clauses 9.5.1, 9.5.3 |
| Conditional logical operators | Complete | 4 of 4, 100% | Evaluate Boolean && or \|\| with short-circuiting. | ECMA-334 2nd edition, clause 14.11.1 |
| Conditional methods | In progress | 11 of 12, 91% | Omit calls to methods according to compilation symbols. | ECMA-334 2nd edition, clause 24.4.2 |
| Conditional operator | Complete | 6 of 6, 100% | Choose one of two expressions using a Boolean condition. | ECMA-334 2nd edition, clause 14.12 |
| Constant expressions | Complete | 935 of 935, 100% | Evaluate permitted expressions at compile time. | ECMA-334 2nd edition, clause 14.15 |
| Constants | Complete | 67 of 67, 100% | Declare compile-time values using const. | ECMA-334 2nd edition, clauses 15.5.2, 17.3 |
| Constructor initializers | Complete | 24 of 24, 100% | Invoke another instance constructor using this or base. | ECMA-334 2nd edition, clause 17.10.1 |
| Continue statement | Complete | 6 of 6, 100% | Advance to the next iteration of the nearest loop. | ECMA-334 2nd edition, clause 15.9.2 |
| Custom event accessors | Complete | 6 of 6, 100% | Control event subscription using explicit add and remove accessors. | ECMA-334 2nd edition, clause 17.7.2 |
| Decimal type | In progress | 16 of 17, 94% | Represent decimal arithmetic values using decimal. | ECMA-334 2nd edition, clause 11.1.6 |
| Default value initialization | Complete | 30 of 30, 100% | Automatically initialize fields, array elements, and default-constructed value types. | ECMA-334 2nd edition, clauses 12.2, 11.1.1 |
| Delegate creation | Complete | 7 of 7, 100% | Create delegates bound to instance or static methods. | ECMA-334 2nd edition, clause 22.2 |
| Delegate invocation | Complete | 6 of 6, 100% | Invoke a delegate's callable target or invocation list. | ECMA-334 2nd edition, clause 22.3 |
| Delegates | Complete | 11 of 11, 100% | Declare callable reference types with a specific signature. | ECMA-334 2nd edition, clause 22.1 |
| Diagnostic directives | Complete | 30 of 30, 100% | Issue explicit compiler errors or warnings using #error and #warning. | ECMA-334 2nd edition, clause 9.5.5 |
| Do statement | Complete | 7 of 7, 100% | Repeat a statement, testing its condition after each iteration. | ECMA-334 2nd edition, clause 15.8.2 |
| Element access | Complete | 18 of 18, 100% | Read or write array elements and indexer values. | ECMA-334 2nd edition, clause 14.5.6 |
| Empty statement | Complete | 1 of 1, 100% | Use a semicolon as a statement that performs no action. | ECMA-334 2nd edition, clause 15.3 |
| Enumeration conversions | Complete | 1 of 1, 100% | Cast between enumeration types and numeric types. | ECMA-334 2nd edition, clause 13.2.2 |
| Enums | Complete | 24 of 24, 100% | Declare named integral constants in a distinct value type. | ECMA-334 2nd edition, clauses 21.1, 21.3 |
| Equality operators | Complete | 178 of 178, 100% | Compare numbers, Booleans, enumerations, references, strings, or delegates for equality. | ECMA-334 2nd edition, clause 14.9 |
| Event assignment | Complete | 1 of 1, 100% | Subscribe or unsubscribe delegate handlers using += or -=. | ECMA-334 2nd edition, clause 14.13.3 |
| Explicit interface implementation | In progress | 13 of 14, 92% | Qualify implementations with interface names to separate conflicting contracts. | ECMA-334 2nd edition, clause 20.4.1 |
| Explicit numeric conversions | Complete | 985 of 985, 100% | Cast between numeric types, possibly losing range or precision. | ECMA-334 2nd edition, clause 13.2.1 |
| Expression statements | Complete | 7 of 7, 100% | Execute permitted expressions as standalone statements. | ECMA-334 2nd edition, clause 15.6 |
| External events | Complete | 52 of 52, 100% | Declare events whose accessors are implemented externally. | ECMA-334 2nd edition, clause 17.7 |
| External indexers | Complete | 66 of 66, 100% | Declare indexers whose accessors are implemented externally. | ECMA-334 2nd edition, clause 17.8 |
| External methods | Complete | 2 of 2, 100% | Declare method implementations supplied outside the compilation unit. | ECMA-334 2nd edition, clause 17.5.7 |
| External properties | Complete | 86 of 86, 100% | Declare properties whose accessors are implemented externally. | ECMA-334 2nd edition, clause 17.6 |
| Field initializers | Complete | 28 of 28, 100% | Initialize fields as part of instance or static initialization. | ECMA-334 2nd edition, clauses 17.4.4, 17.4.5 |
| Field-like events | Complete | 5 of 5, 100% | Declare events whose delegate storage and accessors are synthesized. | ECMA-334 2nd edition, clause 17.7.1 |
| Fields | Complete | 132 of 132, 100% | Declare instance or static storage inside classes and structs. | ECMA-334 2nd edition, clauses 17.4, 17.4.1 |
| Finalizers | Complete | 25 of 25, 100% | Declare cleanup invoked by the runtime when objects become eligible. | ECMA-334 2nd edition, clause 17.12 |
| Finally clauses | Complete | 26 of 26, 100% | Run cleanup when control leaves a try statement. | ECMA-334 2nd edition, clause 15.10 |
| Fixed statement | Complete | 21 of 21, 100% | Pin movable managed storage while using its address. | ECMA-334 2nd edition, clause 25.6 |
| Floating-point types | Complete | 6 of 6, 100% | Represent approximate real numbers using float and double. | ECMA-334 2nd edition, clause 11.1.5 |
| For statement | In progress | 12 of 13, 92% | Repeat with initialization, condition, and iteration expressions. | ECMA-334 2nd edition, clause 15.8.3 |
| Foreach statement | Complete | 35 of 35, 100% | Enumerate arrays or collections using the enumeration pattern or interfaces. | ECMA-334 2nd edition, clause 15.8.4 |
| Goto statement | Complete | 11 of 11, 100% | Transfer control to a label or switch section. | ECMA-334 2nd edition, clause 15.9.3 |
| If statement | Complete | 7 of 7, 100% | Execute branches according to a Boolean condition. | ECMA-334 2nd edition, clause 15.7.1 |
| Implicit constant expression conversions | Complete | 71 of 71, 100% | Convert representable constant integers to permitted smaller integral types. | ECMA-334 2nd edition, clause 13.1.6 |
| Implicit enumeration conversions | Complete | 6 of 6, 100% | Convert the integer constant zero to an enumeration type. | ECMA-334 2nd edition, clause 13.1.3 |
| Implicit numeric conversions | Complete | 672 of 672, 100% | Convert numeric values without casts when permitted by the language. | ECMA-334 2nd edition, clause 13.1.2 |
| Increment and decrement operators | Complete | 30 of 30, 100% | Increase or decrease variables with prefix or postfix operators. | ECMA-334 2nd edition, clauses 14.5.9, 14.6.5 |
| Indexer overloading | No tests yet |  | Declare indexers with different parameter signatures. | ECMA-334 2nd edition, clauses 17.8.1, 14.4.2 |
| IndexerName attribute | Complete | 1 of 1, 100% | Choose an indexer's metadata name through a compiler-recognized attribute. | Not specified in ECMA-334 2nd edition; first specified in ECMA-334 5th edition, clause 22.6 |
| Indexers | Complete | 66 of 66, 100% | Expose get and set accessors indexed by one or more parameters. | ECMA-334 2nd edition, clause 17.8 |
| Inherited interface implementation | Complete | 4 of 4, 100% | Inherit interface implementations from a base class. | ECMA-334 2nd edition, clause 20.4.3 |
| Instance constructors | Complete | 69 of 69, 100% | Initialize new class or struct instances. | ECMA-334 2nd edition, clause 17.10 |
| Integer literals | Complete | 30 of 30, 100% | Write decimal or hexadecimal integers with optional type suffixes. | ECMA-334 2nd edition, clause 9.4.4.2 |
| Integral types | Complete | 32 of 32, 100% | Store signed or unsigned integers using predefined fixed-width types. | ECMA-334 2nd edition, clause 11.1.4 |
| Interface implementation | In progress | 47 of 48, 97% | Supply implementations of interface methods, properties, events, and indexers. | ECMA-334 2nd edition, clause 20.4 |
| Interface inheritance | Complete | 4 of 4, 100% | Extend interface contracts through one or more base interfaces. | ECMA-334 2nd edition, clause 20.1.2 |
| Interface reimplementation | Complete | 4 of 4, 100% | Replace a base class's interface mapping in a derived class. | ECMA-334 2nd edition, clause 20.4.4 |
| Interfaces | Complete | 12 of 12, 100% | Declare contracts implemented by classes or structs. | ECMA-334 2nd edition, clause 20.1 |
| Invocation expressions | Complete | 11 of 11, 100% | Call methods or delegates with argument lists. | ECMA-334 2nd edition, clause 14.5.5 |
| Is operator | Complete | 5 of 5, 100% | Test whether a value is compatible with a type. | ECMA-334 2nd edition, clause 14.9.9 |
| Jagged arrays | Complete | 10 of 10, 100% | Create arrays whose elements are other arrays. | ECMA-334 2nd edition, clause 19.1 |
| Labeled statements | Complete | 5 of 5, 100% | Name statement locations for goto transfers. | ECMA-334 2nd edition, clause 15.4 |
| Line directives | Complete | 33 of 33, 100% | Remap reported source line numbers and filenames, or restore defaults. | ECMA-334 2nd edition, clause 9.5.7 |
| Local variables | Complete | 17 of 17, 100% | Declare explicitly typed local storage with optional initializers. | ECMA-334 2nd edition, clause 15.5.1 |
| Lock statement | Complete | 6 of 6, 100% | Acquire a mutual-exclusion monitor for a statement's duration. | ECMA-334 2nd edition, clause 15.12 |
| Logical negation operator | No tests yet |  | Invert a Boolean value using !. | ECMA-334 2nd edition, clause 14.6.3 |
| Member access | Complete | 45 of 45, 100% | Select members with qualified names and the dot operator. | ECMA-334 2nd edition, clause 14.5.4 |
| Member hiding | Complete | 4 of 4, 100% | Hide inherited members explicitly using new. | ECMA-334 2nd edition, clause 17.2.2 |
| Method overloading | Complete | 59 of 59, 100% | Declare methods sharing a name with distinct signatures. | ECMA-334 2nd edition, clauses 17.5.9, 14.4.2 |
| Methods | Complete | 152 of 152, 100% | Declare callable instance or static members with bodies. | ECMA-334 2nd edition, clauses 17.5, 17.5.2 |
| Module attributes | Complete | 32 of 32, 100% | Attach metadata attributes to the current module using the module target. | ECMA-334 2nd edition, clause 24.2 (implementation-defined target) |
| Multicast delegates | Complete | 129 of 129, 100% | Combine or remove delegate targets using addition and subtraction. | ECMA-334 2nd edition, clauses 14.7.4, 14.7.5 |
| Multidimensional arrays | Complete | 10 of 10, 100% | Store elements indexed by multiple dimensions. | ECMA-334 2nd edition, clause 19.1 |
| Namespaces | Complete | 5 of 5, 100% | Organize type declarations within named or nested namespaces. | ECMA-334 2nd edition, clause 16.2 |
| Nested types | Complete | 30 of 30, 100% | Declare types within other types. | ECMA-334 2nd edition, clause 17.2.6 |
| Null literal | Complete | 2 of 2, 100% | Represent the absence of a reference value. | ECMA-334 2nd edition, clause 9.4.4.6 |
| Object creation expressions | Complete | 32 of 32, 100% | Construct instances using new and constructor arguments. | ECMA-334 2nd edition, clause 14.5.10.1 |
| Object type | Complete | 1 of 1, 100% | Treat values through the common object base type. | ECMA-334 2nd edition, clause 11.2.2 |
| Obsolete attribute | Complete | 4 of 4, 100% | Report warnings or errors when obsolete declarations are used. | ECMA-334 2nd edition, clause 24.4.3 |
| Output parameters | Complete | 50 of 50, 100% | Return values through definitely assigned out parameters. | ECMA-334 2nd edition, clause 17.5.1.3 |
| Override methods | Complete | 18 of 18, 100% | Provide implementations for inherited virtual or abstract methods. | ECMA-334 2nd edition, clause 17.5.4 |
| Parameter arrays | Complete | 50 of 50, 100% | Accept a variable number of arguments through a final params array. | ECMA-334 2nd edition, clause 17.5.1.4 |
| Parenthesized expressions | Complete | 6 of 6, 100% | Group expressions explicitly to control evaluation precedence. | ECMA-334 2nd edition, clause 14.5.3 |
| Pointer arithmetic | Complete | 23 of 23, 100% | Advance pointers or calculate element distances. | ECMA-334 2nd edition, clauses 25.5.5, 25.5.6 |
| Pointer arrays | Complete | 39 of 39, 100% | Store pointer values as elements of managed arrays in unsafe code. | ECMA-334 2nd edition, clauses 25.2, 19.1 |
| Pointer comparison | Complete | 7 of 7, 100% | Compare pointer addresses with equality or ordering operators. | ECMA-334 2nd edition, clause 25.5.7 |
| Pointer conversions | In progress | 27 of 28, 96% | Cast between pointer types and supported integral types. | ECMA-334 2nd edition, clause 25.4 |
| Pointer element access | Complete | 9 of 9, 100% | Index pointer-addressed storage using brackets. | ECMA-334 2nd edition, clause 25.5.3 |
| Pointer indirection | Complete | 3 of 3, 100% | Read or write the value addressed by a pointer. | ECMA-334 2nd edition, clause 25.5.1 |
| Pointer member access | Complete | 4 of 4, 100% | Access pointed-to struct members using ->. | ECMA-334 2nd edition, clause 25.5.2 |
| Pointer types | Complete | 29 of 29, 100% | Represent addresses of unmanaged values using typed or void pointers. | ECMA-334 2nd edition, clause 25.2 |
| Properties | Complete | 86 of 86, 100% | Expose instance or static values through get and set accessors. | ECMA-334 2nd edition, clauses 17.6, 17.6.1, 17.6.2 |
| Readonly fields | Complete | 25 of 25, 100% | Restrict field assignments to declarations and appropriate constructors. | ECMA-334 2nd edition, clause 17.4.2 |
| Real literals | Complete | 9 of 9, 100% | Write floating-point or decimal constants with optional exponents and suffixes. | ECMA-334 2nd edition, clause 9.4.4.3 |
| Reference conversions | Complete | 8 of 8, 100% | Convert compatible class, interface, array, and delegate references. | ECMA-334 2nd edition, clauses 13.1.4, 13.2.3 |
| Reference parameters | Complete | 50 of 50, 100% | Pass writable variable references using ref. | ECMA-334 2nd edition, clause 17.5.1.2 |
| Region directives | Complete | 3 of 3, 100% | Group source text with #region and #endregion. | ECMA-334 2nd edition, clause 9.5.6 |
| Regular string literals | Complete | 5 of 5, 100% | Write strings with backslash escapes. | ECMA-334 2nd edition, clause 9.4.4.5 |
| Return statement | Complete | 9 of 9, 100% | Exit a function member, optionally returning a value. | ECMA-334 2nd edition, clause 15.9.4 |
| Sealed classes | Complete | 17 of 17, 100% | Prevent further class inheritance. | ECMA-334 2nd edition, clause 17.1.1.2 |
| Sealed overrides | Complete | 3 of 3, 100% | Prevent further overriding of an overridden member. | ECMA-334 2nd edition, clause 17.5.5 |
| Shift operators | Complete | 20 of 20, 100% | Shift integral bits left or right. | ECMA-334 2nd edition, clause 14.8 |
| Simple assignment | Complete | 2 of 2, 100% | Store a computed value in a variable, property, or indexer. | ECMA-334 2nd edition, clause 14.13.1 |
| Single-dimensional arrays | Complete | 10 of 10, 100% | Store indexed elements in a single dimension. | ECMA-334 2nd edition, clause 19.1 |
| Sizeof operator | Complete | 4 of 4, 100% | Obtain a value type's storage size. | ECMA-334 2nd edition, clause 25.5.8 |
| Stack allocation | Complete | 2 of 2, 100% | Allocate unmanaged storage on the stack using stackalloc. | ECMA-334 2nd edition, clause 25.7 |
| Static constructors | Complete | 37 of 37, 100% | Initialize type-level state before its prescribed first use. | ECMA-334 2nd edition, clause 17.11 |
| String concatenation | Complete | 61 of 61, 100% | Join string values using addition. | ECMA-334 2nd edition, clause 14.7.4 |
| String type | Complete | 2 of 2, 100% | Represent immutable character sequences using string. | ECMA-334 2nd edition, clause 11.2.3 |
| Structs | Complete | 6 of 6, 100% | Declare value types containing fields and behavior. | ECMA-334 2nd edition, clause 18.1 |
| Switch statement | Complete | 25 of 25, 100% | Select statement sections using constant case labels or default. | ECMA-334 2nd edition, clause 15.7.2 |
| This access | Complete | 9 of 9, 100% | Refer to the current instance using this. | ECMA-334 2nd edition, clause 14.5.7 |
| Throw statement | Complete | 12 of 12, 100% | Raise an exception or rethrow the current exception. | ECMA-334 2nd edition, clause 15.9.5 |
| True and false operators | Complete | 42 of 42, 100% | Declare truth operators used in Boolean contexts and conditional logical operations. | ECMA-334 2nd edition, clauses 17.9.1, 14.16 |
| Try-catch statements | Complete | 26 of 26, 100% | Handle exceptions using typed or general catch clauses. | ECMA-334 2nd edition, clause 15.10 |
| Typeof operator | Complete | 2 of 2, 100% | Obtain a System.Type object describing a type. | ECMA-334 2nd edition, clause 14.5.11 |
| Unary plus and minus operators | Complete | 4 of 4, 100% | Preserve or negate numeric values. | ECMA-334 2nd edition, clauses 14.6.1, 14.6.2 |
| Unboxing conversions | Complete | 5 of 5, 100% | Recover value-type values from boxed object or interface references. | ECMA-334 2nd edition, clause 11.3.2 |
| Unicode escape sequences | Complete | 8 of 8, 100% | Represent Unicode characters with hexadecimal escapes in identifiers and literals. | ECMA-334 2nd edition, clause 9.4.1 |
| Unicode identifiers | Complete | 174 of 174, 100% | Name program elements using Unicode letters and permitted combining characters. | ECMA-334 2nd edition, clause 9.4.2 |
| Unsafe contexts | Complete | 14 of 14, 100% | Permit pointer operations within explicitly unsafe declarations or blocks. | ECMA-334 2nd edition, clause 25.1 |
| User-defined binary operators | Complete | 41 of 41, 100% | Declare overloads for binary operations on user-defined types. | ECMA-334 2nd edition, clause 17.9.2 |
| User-defined conditional logical operators | More tests required | 4 of 4, 100% | Short-circuit user-defined types through overloaded logical and truth operators. | ECMA-334 2nd edition, clause 14.11.2 |
| User-defined explicit conversions | Complete | 16 of 16, 100% | Declare conversion operators requiring explicit casts. | ECMA-334 2nd edition, clause 17.9.3 |
| User-defined implicit conversions | Complete | 16 of 16, 100% | Declare conversion operators invoked without explicit casts. | ECMA-334 2nd edition, clause 17.9.3 |
| User-defined unary operators | Complete | 37 of 37, 100% | Declare overloads for unary operations on user-defined types. | ECMA-334 2nd edition, clause 17.9.1 |
| Using alias directives | Complete | 9 of 9, 100% | Give a namespace or named type a local alias. | ECMA-334 2nd edition, clause 16.3.1 |
| Using namespace directives | Complete | 6 of 6, 100% | Import namespace members for unqualified type references. | ECMA-334 2nd edition, clause 16.3.2 |
| Using statement | Complete | 16 of 16, 100% | Dispose a resource when control leaves its protected statement. | ECMA-334 2nd edition, clause 15.13 |
| Value parameters | Complete | 50 of 50, 100% | Pass parameter values by copying. | ECMA-334 2nd edition, clause 17.5.1.1 |
| Verbatim identifiers | Complete | 174 of 174, 100% | Prefix identifiers with @ to use keywords as names. | ECMA-334 2nd edition, clause 9.4.2 |
| Verbatim string literals | Complete | 5 of 5, 100% | Write multiline strings that preserve backslashes and escape quotes by doubling. | ECMA-334 2nd edition, clause 9.4.4.5 |
| Virtual events | Complete | 16 of 16, 100% | Declare virtual or abstract events and specialize or seal their overrides. | ECMA-334 2nd edition, clause 17.7.4 |
| Virtual indexers | Complete | 66 of 66, 100% | Declare virtual or abstract indexers and specialize or seal their overrides. | ECMA-334 2nd edition, clause 17.8 |
| Virtual methods | Complete | 4 of 4, 100% | Permit derived classes to replace method behavior. | ECMA-334 2nd edition, clause 17.5.3 |
| Virtual properties | Complete | 20 of 20, 100% | Declare virtual or abstract properties and specialize or seal their overrides. | ECMA-334 2nd edition, clause 17.6.3 |
| Volatile fields | Complete | 34 of 34, 100% | Apply volatile access semantics to permitted field types. | ECMA-334 2nd edition, clause 17.4.3 |
| While statement | Complete | 7 of 7, 100% | Repeat a statement while a condition remains true. | ECMA-334 2nd edition, clause 15.8.1 |
| XML documentation comments | No tests yet |  | Attach structured documentation to declarations using XML comments. | ECMA-334 2nd edition, clause E.1 (informative) |
| XML documentation inclusion | No tests yet |  | Include selected external XML fragments in generated API documentation. | Not specified in ECMA-334 2nd edition; first specified in ECMA-334 5th edition, clause D.3.6 (informative) |

## C# 2.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Accessor accessibility | Complete | 115 of 115, 100% | Give one property or indexer accessor more restrictive accessibility. | ECMA-334 4th edition, clause 17.6.2 |
| Anonymous methods | More tests required | 7 of 7, 100% | Create delegate bodies using delegate expressions. | ECMA-334 4th edition, clause 14.5.15 |
| Array conversions to generic interfaces | In progress | 5 of 8, 62% | Convert single-dimensional arrays to compatible generic list and collection interfaces. | ECMA-334 4th edition, clause 19.6 |
| As operator with nullable value types | No tests yet |  | Attempt conversions to nullable value types without throwing on incompatibility. | ECMA-334 4th edition, clause 14.9.11 |
| Attributes on type parameters | No tests yet |  | Attach metadata attributes to generic type or method parameters. | ECMA-334 4th edition, clause 24.2 |
| Conditional attribute classes | More tests required | 1 of 1, 100% | Omit attribute applications according to compilation symbols. | ECMA-334 4th edition, clause 24.4.2.2 |
| Default value expressions | Complete | 5 of 5, 100% | Obtain a type's default value using default(T). | ECMA-334 4th edition, clause 14.5.14 |
| Delegate covariance and contravariance | Complete | 10 of 10, 100% | Bind delegate targets with compatible reference return and parameter types. | ECMA-334 4th edition, clause 22.1 |
| Extern aliases | More tests required | 4 of 4, 100% | Disambiguate namespaces from separately aliased referenced assemblies. | ECMA-334 4th edition, clause 16.3 |
| Fixed-size buffers | More tests required | 1 of 1, 100% | Embed fixed-length primitive buffers inside unsafe structs. | Not specified in ECMA-334 4th edition; first specified in ECMA-334 5th edition, clause 23.8.2 |
| Generic classes | Complete | 44 of 44, 100% | Declare classes parameterized by one or more types. | ECMA-334 4th edition, clause 25.1 |
| Generic delegates | No tests yet |  | Declare callable types parameterized by one or more types. | ECMA-334 4th edition, clause 25.4 |
| Generic interfaces | No tests yet |  | Declare contracts parameterized by one or more types. | ECMA-334 4th edition, clause 25.3 |
| Generic method type inference | In progress | 25 of 26, 96% | Infer generic method arguments from supplied argument types. | ECMA-334 4th edition, clause 25.6.4 |
| Generic methods | No tests yet |  | Declare methods with their own type parameters. | ECMA-334 4th edition, clause 25.6 |
| Generic structs | No tests yet |  | Declare value types parameterized by one or more types. | ECMA-334 4th edition, clause 25.2 |
| Generic type constraints | More tests required | 111 of 111, 100% | Restrict type arguments by base types, interfaces, class, struct, or new(). | ECMA-334 4th edition, clause 25.7 |
| Hidden line directives | More tests required | 32 of 32, 100% | Hide debugger sequence points using #line hidden. | ECMA-334 4th edition, clause 9.5.7 (implementation-defined line indicator) |
| Iterators | More tests required | 66 of 66, 100% | Produce enumerable sequences incrementally using yield return and yield break. | ECMA-334 4th edition, clauses 26, 15.14 |
| Lifted operators | Complete | 5 of 5, 100% | Apply supported operators to nullable value operands. | ECMA-334 4th edition, clause 14.2.7 |
| Lifted user-defined conversions | No tests yet |  | Apply value-type conversion operators to nullable values, preserving null. | ECMA-334 4th edition, clause 13.7.3 |
| Method group conversions | Complete | 10 of 10, 100% | Convert compatible method groups directly to delegates. | ECMA-334 4th edition, clause 13.6 |
| Namespace alias qualifier | Complete | 15 of 15, 100% | Resolve namespace or type names through alias::, including global::. | ECMA-334 4th edition, clause 16.7 |
| Null-coalescing operator | Complete | 1 of 1, 100% | Select a fallback value when the first operand is null. | ECMA-334 4th edition, clause 14.12 |
| Nullable Boolean logical operators | Complete | 7 of 7, 100% | Apply three-valued logic to nullable Boolean operands with & and \|. | ECMA-334 4th edition, clause 14.10.4 |
| Nullable boxing and unboxing | More tests required | 12 of 12, 100% | Box underlying values or null; unbox into compatible nullable values. | ECMA-334 4th edition, clauses 11.3.1, 11.3.2 |
| Nullable conversions | More tests required | 2,923 of 2,923, 100% | Convert between nullable and underlying values with wrapping or unwrapping. | ECMA-334 4th edition, clauses 13.7.1, 13.7.2 |
| Nullable value types | Complete | 12 of 12, 100% | Represent either a value-type value or null using T?. | ECMA-334 4th edition, clause 11.4 |
| Partial types | Complete | 9 of 9, 100% | Split class, struct, or interface declarations across source locations. | ECMA-334 4th edition, clause 17.1.4 |
| Pragma checksum directives | More tests required | 2 of 2, 100% | Specify external source-document checksums with #pragma checksum. | ECMA-334 4th edition, clause 9.5.8 (implementation-defined pragma text) |
| Pragma warning directives | Complete | 2 of 2, 100% | Disable or restore compiler warnings with #pragma warning. | ECMA-334 4th edition, clause 9.5.8 (implementation-defined pragma text) |
| Sizeof in safe code | Complete | 5 of 5, 100% | Use sizeof for predefined unmanaged types outside unsafe contexts. | ECMA-334 4th edition, clause 27.5.8 |
| Static classes | Complete | 21 of 21, 100% | Declare types containing only static members and prohibit instantiation. | ECMA-334 4th edition, clause 17.1.1.3 |
| Switch on Boolean values | More tests required | 27 of 27, 100% | Use true and false as switch case labels. | Not specified in ECMA-334 4th edition; first specified in ECMA-334 5th edition, clause 13.8.3 |
| Switch on nullable values | More tests required | 27 of 27, 100% | Use nullable switch operands and match null with a case label. | Not specified in ECMA-334 4th edition; first specified in ECMA-334 5th edition, clause 13.8.3 |
| Type parameter conversions | More tests required | 3 of 3, 100% | Convert generic parameter values according to their declared constraints. | ECMA-334 4th edition, clause 25.7.4 |
| Unbound generic types in typeof | Complete | 5 of 5, 100% | Refer to generic definitions with omitted arguments inside typeof. | ECMA-334 4th edition, clause 14.5.11 |
| XML documentation for type parameters | No tests yet |  | Document and reference generic type parameters in XML comments. | ECMA-334 4th edition, clauses E.1, E.2.15, E.2.16 (informative) |

## C# 3.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Anonymous types | In progress | 12 of 13, 92% | Create unnamed immutable types with inferred properties. | ECMA-334 7th edition, clause 12.8.16.7 |
| Auto-implemented properties | Complete | 3 of 3, 100% | Synthesize backing storage for properties with semicolon accessors. | ECMA-334 7th edition, clause 15.7.4 |
| Collection initializers | In progress | 6 of 7, 85% | Add elements to a new collection using initializer syntax. | ECMA-334 7th edition, clause 12.8.16.4 |
| Expression trees | Not yet | 0 of 1, 0% | Convert supported lambdas into inspectable expression-tree objects. | ECMA-334 7th edition, clause 8.6 |
| Extension methods | More tests required | 9 of 9, 100% | Invoke static methods as instance-style calls through a this parameter. | ECMA-334 7th edition, clause 15.6.10 |
| Implicitly typed arrays | Complete | 28 of 28, 100% | Infer an array's element type from its initializer values. | ECMA-334 7th edition, clause 12.8.16.5 |
| Implicitly typed local variables | In progress | 61 of 63, 96% | Infer local variable types using var and an initializer. | ECMA-334 7th edition, clauses 13.6.2, 13.9.5 |
| Lambda expressions | In progress | 47 of 51, 92% | Write anonymous functions using =>. | ECMA-334 7th edition, clause 12.19 |
| Object initializers | Complete | 11 of 11, 100% | Assign accessible members when constructing an object. | ECMA-334 7th edition, clause 12.8.16.3 |
| Partial methods | More tests required | 34 of 34, 100% | Declare optional private void hooks whose unused calls can disappear. | ECMA-334 7th edition, clause 15.6.9 |
| Query expressions | In progress | 29 of 33, 87% | Express filtering, projection, ordering, grouping, joins, and continuations with query syntax. | ECMA-334 7th edition, clause 12.20 |

## C# 4.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Dynamic binding | In progress | 9 of 14, 64% | Resolve selected operations at runtime using dynamic. | ECMA-334 7th edition, clauses 8.7, 12.3.3 |
| Generic covariance and contravariance | More tests required | 45 of 45, 100% | Permit compatible conversions between variant generic interfaces and delegates. | ECMA-334 7th edition, clauses 18.2.3, 20.2 |
| Named arguments | Complete | 25 of 25, 100% | Identify call arguments by their parameter names. | ECMA-334 7th edition, clause 12.6.2 |
| Optional parameters | In progress | 84 of 90, 93% | Declare default parameter values used when arguments are omitted. | ECMA-334 7th edition, clause 15.6.2 |

## C# 5.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Asynchronous functions | In progress | 38 of 41, 92% | Suspend async methods or anonymous functions using await. | ECMA-334 5th edition, clauses 15.15, 12.8.8 |
| Caller information attributes | In progress | 27 of 28, 96% | Supply caller member names, file paths, or line numbers to optional parameters. | ECMA-334 5th edition, clause 22.5.5 |

## C# 6.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Auto-property initializers | Complete | 6 of 6, 100% | Initialize automatically implemented properties directly in their declarations. | ECMA-334 6th edition, clause 14.7.4 |
| Await in catch and finally blocks | In progress | 17 of 22, 77% | Await asynchronous operations within catch or finally blocks. | ECMA-334 6th edition, clause 11.8.8 |
| Enum underlying type names | No tests yet |  | Specify an enum's integral underlying type using a qualified type name. | ECMA-334 6th edition, clause 18.2 |
| Exception filters | Complete | 31 of 31, 100% | Select catch clauses using when expressions before stack unwinding. | ECMA-334 6th edition, clause 12.11 |
| Expression-bodied conversion operators | No tests yet |  | Define conversion bodies with a single expression. | ECMA-334 6th edition, clause 14.10.1 |
| Expression-bodied indexers | Complete | 78 of 78, 100% | Define indexer getters directly using =>. | ECMA-334 6th edition, clause 14.9 |
| Expression-bodied methods | Complete | 89 of 89, 100% | Define method bodies with a single expression. | ECMA-334 6th edition, clause 14.6.1 |
| Expression-bodied operators | No tests yet |  | Define operator bodies with a single expression. | ECMA-334 6th edition, clause 14.10.1 |
| Expression-bodied read-only properties | Complete | 33 of 33, 100% | Define property getters directly using =>. | ECMA-334 6th edition, clause 14.7.1 |
| Extension Add methods in collection initializers | In progress | 7 of 8, 87% | Use extension Add methods when processing collection initializer elements. | ECMA-334 6th edition, clause 11.7.15.4 |
| Getter-only auto-properties | Complete | 6 of 6, 100% | Synthesize read-only properties assignable in constructors or initializers. | ECMA-334 6th edition, clause 14.7.4 |
| Indexer initializers | In progress | 14 of 15, 93% | Assign indexed elements inside object or collection initializers. | ECMA-334 6th edition, clause 11.7.15.3 |
| Interpolated strings | In progress | 23 of 28, 82% | Embed expressions and formatting into string literals using $ syntax. | ECMA-334 6th edition, clause 11.7.3 |
| Nameof expressions | In progress | 17 of 18, 94% | Produce names of referenced program elements as constant strings. | ECMA-334 6th edition, clause 11.7.20 |
| Null-conditional element access | In progress | 6 of 8, 75% | Access an indexed element only when its receiver is non-null. | ECMA-334 6th edition, clause 11.7.11 |
| Null-conditional member access | In progress | 12 of 16, 75% | Access members or invoke delegates only when receivers are non-null. | ECMA-334 6th edition, clauses 11.7.7, 11.7.9 |
| Null-conditional projection initializers | In progress | 22 of 26, 84% | Infer anonymous-type property names from null-conditional member access. | ECMA-334 6th edition, clauses 11.7.7, 11.7.15.7 |
| Using static directives | Complete | 8 of 8, 100% | Import accessible static members and nested types into scope. | ECMA-334 6th edition, clause 13.5.4 |

## C# 7.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Binary integer literals | Complete | 44 of 44, 100% | Write integers in base two using a 0b prefix. | ECMA-334 7th edition, clause 6.4.5.3 |
| Constant patterns | Complete | 7 of 7, 100% | Match values against constants, including null. | ECMA-334 7th edition, clause 11.2.3 |
| Declaration patterns | Complete | 11 of 11, 100% | Test a value's type and introduce a typed variable. | ECMA-334 7th edition, clause 11.2.2 |
| Deconstruction | More tests required | 7 of 7, 100% | Extract tuple or Deconstruct results into separately assigned variables. | ECMA-334 7th edition, clause 12.7 |
| Digit separators | Complete | 54 of 54, 100% | Separate digits in numeric literals with underscores. | ECMA-334 7th edition, clauses 6.4.5.3, 6.4.5.4 |
| Discards | More tests required | 2 of 2, 100% | Use _ where an output, deconstruction result, or pattern value is unnecessary. | ECMA-334 7th edition, clause 9.2.9.1 |
| Expression-bodied accessors | More tests required | 62 of 62, 100% | Define property, indexer, or event accessors using =>. | ECMA-334 7th edition, clauses 15.7.3, 15.8.3 |
| Expression-bodied constructors | Complete | 82 of 82, 100% | Define instance or static constructor bodies using =>. | ECMA-334 7th edition, clauses 15.11.1, 15.12 |
| Expression-bodied finalizers | Complete | 28 of 28, 100% | Define finalizer bodies using =>. | ECMA-334 7th edition, clause 15.13 |
| Generalized async return types | More tests required | 24 of 24, 100% | Return task-like types implementing the async builder pattern. | ECMA-334 7th edition, clause 15.15.2 |
| Local functions | In progress | 25 of 28, 89% | Declare named functions inside another function body. | ECMA-334 7th edition, clause 13.6.4 |
| Out variable declarations | Complete | 11 of 11, 100% | Declare explicitly or implicitly typed variables within out arguments. | ECMA-334 7th edition, clause 12.17 |
| Pattern matching in switch statements | More tests required | 43 of 43, 100% | Select switch sections using patterns and optional when guards. | ECMA-334 7th edition, clause 13.8.3 |
| Ref locals | Complete | 6 of 6, 100% | Keep references to existing storage in local variables. | ECMA-334 7th edition, clause 13.6.2.4 |
| Ref returns | In progress | 231 of 233, 99% | Return references to storage from methods, delegates, properties, or indexers. | ECMA-334 7th edition, clauses 15.6.1, 15.7.1, 15.9.1, 20.2, 12.19.1 |
| Throw expressions | In progress | 7 of 9, 77% | Use throw within supported expression contexts. | ECMA-334 7th edition, clause 12.16 |
| Tuple conversions | More tests required | 7 of 7, 100% | Convert tuples element by element between compatible tuple types. | ECMA-334 7th edition, clauses 10.2.13, 10.3.6 |
| Tuple types and expressions | Complete | 27 of 27, 100% | Represent ordered heterogeneous values with optional element names. | ECMA-334 7th edition, clauses 8.3.11, 12.8.6 |
| Var patterns | In progress | 2 of 4, 50% | Match any value and bind it to an inferred variable. | ECMA-334 7th edition, clause 11.2.4 |

## C# 7.1

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Async Main | More tests required | 28 of 28, 100% | Use task-returning Main methods as executable entry points. | ECMA-334 7th edition, clause 7.1 |
| Default literal expressions | Complete | 7 of 7, 100% | Infer the type of a default value from its context. | ECMA-334 7th edition, clause 12.8.20 |
| Inferred tuple element names | More tests required | 14 of 14, 100% | Infer tuple element names from source variables or member accesses. | ECMA-334 7th edition, clause 12.8.6 |
| Pattern matching with generic type parameters | Complete | 12 of 12, 100% | Match values whose static type is a generic type parameter. | ECMA-334 7th edition, clause 11.2.2 |

## C# 7.2

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Conditional ref expressions | In progress | 28 of 30, 93% | Select a reference to storage using a conditional expression. | ECMA-334 7th edition, clause 12.18 |
| In parameters | More tests required | 17 of 17, 100% | Pass values by readonly reference using in. | ECMA-334 7th edition, clause 15.6.2.3 |
| Leading digit separators | Complete | 46 of 46, 100% | Place underscores after binary or hexadecimal integer prefixes. | ECMA-334 7th edition, clause 6.4.5.3 |
| Non-trailing named arguments | Complete | 12 of 12, 100% | Allow positional arguments after correctly positioned named arguments. | ECMA-334 7th edition, clause 12.6.2.2 |
| Private protected access | Complete | 38 of 38, 100% | Permit member access only to derived types within the assembly. | ECMA-334 7th edition, clause 7.5.2 |
| Readonly structs | Complete | 13 of 13, 100% | Declare structs whose instance fields and behavior preserve readonly semantics. | ECMA-334 7th edition, clause 16.2.2 |
| Ref extension methods | More tests required | 14 of 14, 100% | Pass struct extension-method receivers by writable or readonly reference. | ECMA-334 7th edition, clause 15.6.10 |
| Ref readonly locals | Complete | 9 of 9, 100% | Keep readonly references to existing storage in local variables. | ECMA-334 7th edition, clause 13.6.2.4 |
| Ref readonly returns | Complete | 221 of 221, 100% | Return readonly references from methods, delegates, properties, or indexers. | ECMA-334 7th edition, clauses 15.6.1, 15.7.1, 15.9.1, 20.2 |
| Ref structs | Complete | 17 of 17, 100% | Declare stack-confined structs that cannot become ordinary heap objects. | ECMA-334 7th edition, clause 16.2.3 |
| Stackalloc to Span | Complete | 2 of 2, 100% | Convert stackalloc storage to Span<T> without exposing pointers. | ECMA-334 7th edition, clause 23.9 |

## C# 7.3

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Attributes on backing fields | In progress | 54 of 55, 98% | Apply field-targeted attributes to auto-property backing fields. | ECMA-334 7th edition, clause 22.3 |
| Delegate constraints | In progress | 99 of 107, 92% | Allow System.Delegate or MulticastDelegate as generic base-type constraints. | ECMA-334 7th edition, clause 15.2.5 |
| Enum constraints | In progress | 99 of 107, 92% | Allow System.Enum as a generic base-type constraint. | ECMA-334 7th edition, clause 15.2.5 |
| Expression variables in initializers and queries | In progress | 97 of 98, 98% | Allow out variables and patterns in additional initialization and query contexts. | ECMA-334 7th edition, clauses 7.3, 12.20 |
| Pattern-based fixed statements | Complete | 41 of 41, 100% | Pin types exposing a suitable GetPinnableReference method. | ECMA-334 7th edition, clause 23.7 |
| Ref for-loop variables | More tests required | 47 of 47, 100% | Declare reference variables in a for loop's initializer. | ECMA-334 7th edition, clauses 13.9.4, 13.6.2 |
| Ref foreach iteration variables | In progress | 53 of 55, 96% | Iterate using writable or readonly references to collection elements. | ECMA-334 7th edition, clause 13.9.5 |
| Ref reassignment | Complete | 10 of 10, 100% | Rebind a ref local to reference different storage. | ECMA-334 7th edition, clause 12.21.3 |
| Stackalloc initializers | Complete | 7 of 7, 100% | Initialize stack-allocated storage using explicit or inferred element lists. | ECMA-334 7th edition, clause 23.9 |
| Tuple equality operators | In progress | 7 of 9, 77% | Compare tuples element by element with == and !=. | ECMA-334 7th edition, clause 12.12.11 |
| Unmanaged constraints | In progress | 99 of 107, 92% | Require generic type arguments to be unmanaged types. | ECMA-334 7th edition, clause 15.2.5 |
| Unpinned fixed buffer indexing | More tests required | 11 of 11, 100% | Index fixed buffers through movable receivers without a fixed statement. | ECMA-334 7th edition, clause 23.8.3 |

## C# 8.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Alternative interpolated verbatim strings | No tests yet |  | Start interpolated verbatim strings with @$ as well as $@. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/alternative-interpolated-verbatim.md) |
| Async iterators | No tests yet |  | Produce asynchronous sequences with async methods containing yield statements. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/async-streams.md) |
| Await foreach | No tests yet |  | Consume asynchronous enumerations using await foreach. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/async-streams.md) |
| Await using declarations | No tests yet |  | Await resource disposal when a using declaration's scope ends. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/async-using.md) |
| Await using statements | No tests yet |  | Await resource disposal after leaving a using statement's body. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/async-using.md) |
| Constraints on overrides and explicit implementations | No tests yet |  | Specify class or struct constraints to disambiguate inherited nullable type parameters. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/constraints-in-overrides.md) |
| Default interface members | No tests yet |  | Provide default implementations and static or nonpublic members inside interfaces. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/default-interface-methods.md) |
| Discard patterns | No tests yet |  | Match any input without binding a variable using _. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/patterns.md) |
| Indices from the end | No tests yet |  | Use ^ to count backwards from a collection's end. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/ranges.md) |
| Notnull constraints | No tests yet |  | Require generic arguments to be nonnullable reference or value types. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/notnull-constraint.md) |
| Null constant patterns on pointers | No tests yet |  | Test pointer values for null using a constant pattern. | [compiler source](https://github.com/dotnet/roslyn/blob/67ebca858d83d631030cb1b17d97ae96f7c6a5e8/src/Compilers/CSharp/Portable/Errors/MessageID.cs) |
| Null-coalescing assignment | No tests yet |  | Assign a fallback value only when the destination is null. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/null-coalescing-assignment.md) |
| Null-coalescing with unconstrained type parameters | No tests yet |  | Use unconstrained generic values as the left operand of ??. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/unconstrained-null-coalescing.md) |
| Null-forgiving operator | Complete | 2 of 2, 100% | Suppress nullable flow warnings for an expression using postfix !. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/nullable-reference-types-specification.md) |
| Nullable analysis attributes | No tests yet |  | Describe parameter and return nullability contracts recognized by compiler flow analysis. | [Microsoft Learn](https://learn.microsoft.com/en-us/dotnet/csharp/language-reference/attributes/nullable-analysis) |
| Nullable directives | No tests yet |  | Control nullable annotation and warning contexts within source files. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/nullable-reference-types-specification.md) |
| Nullable reference type constraints | Complete | 2 of 2, 100% | Use class? to allow nullable reference type arguments. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/nullable-reference-types-specification.md) |
| Nullable reference types | Complete | 2 of 2, 100% | Express reference nullability and receive warnings for potentially unsafe null uses. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/nullable-reference-types-specification.md) |
| Obsolete property accessors | No tests yet |  | Mark individual property accessors obsolete without marking the entire property. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/obsolete-accessor.md) |
| Pattern-based disposal | No tests yet |  | Dispose ref structs through a suitable Dispose method without implementing IDisposable. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/using.md) |
| Positional patterns | No tests yet |  | Match values obtained through a type's Deconstruct method. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/patterns.md) |
| Property patterns | No tests yet |  | Match an object's accessible properties or fields against nested patterns. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/patterns.md) |
| Ranges | No tests yet |  | Use .. to describe contiguous slices of supported collections. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/ranges.md) |
| Readonly members | No tests yet |  | Mark individual struct members readonly to prevent changes to instance state. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/readonly-instance-members.md) |
| Stackalloc in nested expressions | Complete | 7 of 7, 100% | Use stackalloc expressions within additional expression contexts. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/nested-stackalloc.md) |
| Static local functions | No tests yet |  | Declare local functions that cannot capture enclosing variables or instance state. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/static-local-functions.md) |
| Switch expressions | Complete | 11 of 11, 100% | Select an expression result using ordered pattern arms and optional guards. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/patterns.md) |
| Tuple patterns | No tests yet |  | Match tuple elements positionally using nested patterns. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/patterns.md) |
| Unmanaged constructed types | No tests yet |  | Treat suitable constructed generic structs as unmanaged types. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/constructed-unmanaged.md) |
| Using declarations | No tests yet |  | Dispose local resources when control leaves their containing scope. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/using.md) |

## C# 9.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Attributes on local functions | No tests yet |  | Attach attributes to local functions and their parameters or type parameters. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/local-function-attributes.md) |
| Covariant return types | No tests yet |  | Return more derived reference types from overriding methods or readonly properties. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/covariant-returns.md) |
| Default constraints | No tests yet |  | Disambiguate inherited unconstrained nullable type parameters using where T : default. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/nullable-reference-types-specification.md) |
| Extended partial methods | No tests yet |  | Declare implemented partial methods with accessibility, nonvoid returns, or out parameters. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/extending-partial-methods.md) |
| Extension GetAsyncEnumerator | No tests yet |  | Use extension GetAsyncEnumerator methods to supply await foreach patterns. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/extension-getenumerator.md) |
| Extension GetEnumerator | No tests yet |  | Use extension GetEnumerator methods to supply foreach enumeration patterns. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/extension-getenumerator.md) |
| Extern local functions | No tests yet |  | Declare static local functions implemented outside the compilation. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/local-function-attributes.md) |
| Function pointers | In progress | 8 of 10, 80% | Declare and invoke typed managed or unmanaged function pointers. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/function-pointers.md) |
| Init-only setters | No tests yet |  | Allow property or indexer assignment during construction using init accessors. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/init.md) |
| Lambda discard parameters | No tests yet |  | Declare multiple ignored parameters named _ in anonymous functions. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/lambda-discard-parameters.md) |
| Logical patterns | No tests yet |  | Combine patterns using and, or, and not. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/patterns3.md) |
| MemberNotNull attributes | No tests yet |  | Declare member initialization postconditions recognized by nullable flow analysis. | [Microsoft Learn](https://learn.microsoft.com/en-us/dotnet/csharp/language-reference/attributes/nullable-analysis#helper-methods-membernotnull-and-membernotnullwhen) |
| Module initializers | No tests yet |  | Run designated static methods before other code in their module. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/module-initializers.md) |
| Native-sized integers | More tests required | 1,495 of 1,495, 100% | Use nint and nuint for integer arithmetic matching the platform pointer size. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/native-integers.md) |
| Parenthesized patterns | No tests yet |  | Group patterns explicitly to control combinator precedence. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/patterns3.md) |
| Record classes | No tests yet |  | Declare reference types with synthesized equality, printing, and optional positional members. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/records.md) |
| Relational patterns | No tests yet |  | Match values against ordered comparisons with constants. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/patterns3.md) |
| SkipLocalsInit attribute | No tests yet |  | Request omission of automatic local-storage initialization through a compiler-recognized attribute. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/skip-localsinit.md) |
| Static anonymous functions | No tests yet |  | Prevent lambdas and anonymous methods from capturing surrounding state. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/static-anonymous-functions.md) |
| Target-typed conditional expressions | Complete | 12 of 12, 100% | Convert conditional branches using a shared target type. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/target-typed-conditional-expression.md) |
| Target-typed new expressions | Complete | 11 of 11, 100% | Omit constructed type names when the target provides the type. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/target-typed-new.md) |
| Top-level statements | No tests yet |  | Write an executable entry point directly at compilation-unit scope. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/top-level-statements.md) |
| Type patterns | No tests yet |  | Match a type without declaring a pattern variable. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/patterns3.md) |
| Unconstrained type parameter annotations | In progress | 2 of 3, 66% | Annotate unconstrained generic parameters with ? to describe nullable values. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/unconstrained-type-parameter-annotations.md) |
| With expressions on records | No tests yet |  | Create modified copies of record values using with initializers. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-9.0/records.md) |

## C# 10.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Attributes on lambdas | No tests yet |  | Attach attributes to lambdas, their parameters, or their return values. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/lambda-improvements.md) |
| CallerArgumentExpression attribute | Complete | 2 of 2, 100% | Capture a caller's argument source expression as an optional string parameter. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/caller-argument-expression.md) |
| Constant interpolated strings | Complete | 10 of 10, 100% | Use interpolation consisting of constant strings in constant expressions. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/constant_interpolated_strings.md) |
| Enhanced line directives | No tests yet |  | Map generated code spans to source line and character positions. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/enhanced-line-directives.md) |
| Explicit lambda return types | No tests yet |  | Specify a lambda's return type before its parameter list. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/lambda-improvements.md) |
| Explicit record class declarations | No tests yet |  | Spell record class explicitly when declaring a reference record. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/record-structs.md) |
| Extended property patterns | No tests yet |  | Match nested members using dotted property paths. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/extended-property-patterns.md) |
| File-scoped namespaces | No tests yet |  | Declare a namespace covering the rest of a file using a semicolon. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/file-scoped-namespaces.md) |
| Global using directives | No tests yet |  | Apply namespace imports, aliases, or static imports throughout a compilation. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/GlobalUsingDirective.md) |
| Implicit implementation of nonpublic interface members | No tests yet |  | Implement accessible nonpublic interface members without explicit interface qualification. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-8.0/default-interface-methods.md) |
| Interpolated string handlers | In progress | 12 of 27, 44% | Build interpolated values through compiler-recognized handler constructors and append methods. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/improved-interpolated-strings.md) |
| Method-level async builders | No tests yet |  | Override the async builder type for an individual method. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/async-method-builders.md) |
| Mixed deconstruction declarations and assignments | No tests yet |  | Combine newly declared and existing variables in one deconstruction. | [Microsoft Learn](https://learn.microsoft.com/en-us/dotnet/csharp/whats-new/csharp-version-history#c-version-10) |
| Natural delegate types | In progress | 12 of 13, 92% | Infer delegate types for lambdas and unambiguous method groups without explicit targets. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/lambda-improvements.md) |
| Parameterless struct constructors | No tests yet |  | Declare public parameterless instance constructors on structs. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/parameterless-struct-constructors.md) |
| Record positional fields | No tests yet |  | Use existing fields to represent matching positional record parameters. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/record-structs.md) |
| Record structs | No tests yet |  | Declare value types with synthesized equality, printing, and optional positional members. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/record-structs.md) |
| Sealed record ToString | No tests yet |  | Seal a record's ToString override while allowing further record inheritance. | [Microsoft Learn](https://learn.microsoft.com/en-us/dotnet/csharp/whats-new/csharp-version-history#c-version-10) |
| Struct field initializers | No tests yet |  | Initialize struct instance fields or auto-properties in their declarations. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/parameterless-struct-constructors.md) |
| With expressions on anonymous types | No tests yet |  | Create modified anonymous-type values using with initializers. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/record-structs.md) |
| With expressions on structs | No tests yet |  | Create modified copies of ordinary struct values using with initializers. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-10.0/record-structs.md) |

## C# 11.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Auto-default structs | No tests yet |  | Automatically initialize struct fields left unassigned by constructors. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/auto-default-structs.md) |
| Checked user-defined conversions | In progress | 2 of 5, 40% | Declare explicit conversions selected within checked conversion contexts. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/checked-user-defined-operators.md) |
| Checked user-defined operators | In progress | 2 of 5, 40% | Declare operator implementations selected within checked arithmetic contexts. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/checked-user-defined-operators.md) |
| Extended nameof scope | No tests yet |  | Refer to parameters in nameof expressions inside relevant attributes. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/extended-nameof-scope.md) |
| File-local types | No tests yet |  | Restrict top-level types to the source file declaring them. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/file-local-types.md) |
| Generic attributes | No tests yet |  | Declare and apply attribute classes with generic type arguments. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/generic-attributes.md) |
| Interpolated raw string literals | Not yet | 0 of 1, 0% | Interpolate raw strings using dollar counts to control brace delimiters. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/raw-string-literal.md) |
| List patterns | No tests yet |  | Match indexable collections against ordered element patterns. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/list-patterns.md) |
| Newlines in interpolation expressions | No tests yet |  | Write interpolation expressions across lines inside ordinary interpolated strings. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/new-line-in-interpolation.md) |
| Numeric IntPtr and UIntPtr | More tests required | 1 of 1, 100% | Treat native integer keywords as aliases for IntPtr and UIntPtr. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/numeric-intptr.md) |
| Raw string literals | No tests yet |  | Write strings with flexible quote delimiters and controlled multiline indentation. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/raw-string-literal.md) |
| Ref fields | No tests yet |  | Store references in fields of ref structs. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/low-level-struct-improvements.md) |
| Relaxed shift operator requirements | No tests yet |  | Declare shift operators whose right operand has a type other than int. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/relaxing_shift_operator_requirements.md) |
| Required members | No tests yet |  | Require initialization of marked fields or properties during object construction. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/required-members.md) |
| Scoped references and values | In progress | 1 of 3, 33% | Limit parameter or local reference lifetimes explicitly using scoped. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/low-level-struct-improvements.md) |
| Slice patterns | No tests yet |  | Match variable-length portions inside list patterns using two dots. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/list-patterns.md) |
| Span character constant patterns | No tests yet |  | Match Span<char> or ReadOnlySpan<char> values against constant string patterns. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/pattern-match-span-of-char-on-string.md) |
| Static abstract interface members | In progress | 8 of 20, 40% | Declare static contracts callable through constrained type parameters. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/static-abstracts-in-interfaces.md) |
| Static virtual interface members | No tests yet |  | Provide overridable default static implementations in interfaces. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/static-abstracts-in-interfaces.md) |
| UnscopedRef attribute | No tests yet |  | Override default reference escape restrictions on supported members or parameters. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/low-level-struct-improvements.md) |
| Unsigned right shift | No tests yet |  | Shift integer bits right with zero extension using >>> or >>>=. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/unsigned-right-shift-operator.md) |
| UTF-8 string literals | Not yet | 0 of 1, 0% | Produce UTF-8 byte data directly from literals suffixed with u8. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-11.0/utf8-string-literals.md) |

## C# 12.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Alias any type | No tests yet |  | Alias tuple, array, pointer, and other supported types with using directives. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-12.0/using-alias-types.md) |
| Collection expression spread elements | No tests yet |  | Insert all elements of another collection using .. inside a collection expression. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-12.0/collection-expressions.md) |
| Collection expressions | No tests yet |  | Create arrays, spans, collections, or builder-backed values with bracketed element lists. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-12.0/collection-expressions.md) |
| Experimental attribute | No tests yet |  | Report designated diagnostics when consuming APIs marked experimental. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-12.0/experimental-attribute.md) |
| Inline arrays | No tests yet |  | Declare fixed-length struct storage with compiler-supported indexing, iteration, and span conversions. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-12.0/inline-arrays.md) |
| Nameof instance member access | No tests yet |  | Reference instance members in nameof without constructing an instance receiver. | [proposal](https://github.com/dotnet/csharplang/issues/4037) |
| Optional and params method group inference | No tests yet |  | Infer delegates preserving method group parameter defaults and params behavior. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-12.0/lambda-method-group-defaults.md) |
| Optional lambda parameters | No tests yet |  | Declare default parameter values on lambda expressions. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-12.0/lambda-method-group-defaults.md) |
| Params arrays in lambdas | No tests yet |  | Declare variable-length array parameters on lambda expressions. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-12.0/lambda-method-group-defaults.md) |
| Primary constructors for classes | No tests yet |  | Declare ordinary class constructor parameters directly after the class name. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-12.0/primary-constructors.md) |
| Primary constructors for structs | No tests yet |  | Declare ordinary struct constructor parameters directly after the struct name. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-12.0/primary-constructors.md) |
| Ref readonly parameters | No tests yet |  | Request readonly references while warning about omitted annotations or temporary arguments. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-12.0/ref-readonly-parameters.md) |

## C# 13.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Allows ref struct anti-constraints | No tests yet |  | Permit stack-confined types as generic arguments through allows ref struct. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-13.0/ref-struct-interfaces.md) |
| Escape character escape sequence | No tests yet |  | Represent the ESC character using the string or character escape \e. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-13.0/esc-escape-sequence.md) |
| Implicit indexer access in object initializers | No tests yet |  | Use from-end indices with implicit indexers inside object initializers. | [Microsoft Learn](https://learn.microsoft.com/en-us/dotnet/csharp/whats-new/csharp-13#implicit-index-access) |
| Lock object semantics | No tests yet |  | Use System.Threading.Lock's scope-based API when locking a statically typed Lock. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-13.0/lock-object.md) |
| Overload resolution priority | No tests yet |  | Prefer overloads according to compiler-recognized priority attributes. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-13.0/overload-resolution-priority.md) |
| Params collections | No tests yet |  | Accept expanded arguments through supported collection types beyond arrays. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-13.0/params-collections.md) |
| Partial indexers | No tests yet |  | Split indexer declarations and implementations across partial type declarations. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-13.0/partial-properties.md) |
| Partial properties | No tests yet |  | Split property declarations and implementations across partial type declarations. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-13.0/partial-properties.md) |
| Ref locals in async methods and iterators | No tests yet |  | Use reference locals between suspension points in async methods or iterators. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-13.0/ref-unsafe-in-iterators-async.md) |
| Ref struct interfaces | No tests yet |  | Allow ref structs to implement interfaces without boxing conversions. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-13.0/ref-struct-interfaces.md) |
| Ref struct locals in async methods and iterators | No tests yet |  | Use stack-confined values between suspension points in async methods or iterators. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-13.0/ref-unsafe-in-iterators-async.md) |
| Unsafe contexts in iterators | No tests yet |  | Allow unsafe code in iterator segments outside yield statements. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-13.0/ref-unsafe-in-iterators-async.md) |

## C# 14.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Extension block methods | No tests yet |  | Declare instance extension methods inside shared receiver blocks. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/extensions.md) |
| Extension operators | No tests yet |  | Declare operators extending existing types inside extension blocks. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/extension-operators.md) |
| Extension properties | No tests yet |  | Declare instance properties extending an existing type. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/extensions.md) |
| Field-backed properties | No tests yet |  | Access compiler-synthesized property storage using the contextual keyword field. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/field-keyword.md) |
| First-class span conversions | No tests yet |  | Use built-in implicit array, string, and span conversions in additional language contexts. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/first-class-span-types.md) |
| Ignored directives for file-based apps | No tests yet |  | Permit #: directives that C# ignores while SDK tooling interprets them. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/ignored-directives.md) |
| Named arguments in expression trees | No tests yet |  | Name call arguments when creating expression trees. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/optional-and-named-parameters-in-expression-trees.md) |
| Null-conditional assignment | No tests yet |  | Assign through member or element access only when its receiver is nonnull. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/null-conditional-assignment.md) |
| Optional arguments in expression trees | No tests yet |  | Omit optional call arguments when creating expression trees. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/optional-and-named-parameters-in-expression-trees.md) |
| Partial constructors | No tests yet |  | Split instance constructor declarations and implementations across partial declarations. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/partial-events-and-constructors.md) |
| Partial events | No tests yet |  | Split event declarations and accessor implementations across partial declarations. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/partial-events-and-constructors.md) |
| Simple lambda parameters with modifiers | No tests yet |  | Use lambda parameter modifiers while omitting explicit parameter types. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/simple-lambda-parameters-with-modifiers.md) |
| Static extension methods | No tests yet |  | Declare methods callable as static members of an extended type. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/extensions.md) |
| Static extension properties | No tests yet |  | Declare properties callable as static members of an extended type. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/extensions.md) |
| Unbound generic types in nameof | No tests yet |  | Obtain generic type names without supplying unused type arguments. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/unbound-generic-types-in-nameof.md) |
| User-defined compound assignment operators | No tests yet |  | Define instance operators that modify compound-assignment targets directly. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/user-defined-compound-assignment.md) |
| User-defined instance increment and decrement | No tests yet |  | Define instance increment or decrement operators that modify their receivers directly. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-14.0/user-defined-compound-assignment.md) |

## C# 15.0

| feature | status | suite tests passed | what it is | specification |
|---|---|---|---|---|
| Closed hierarchies | No tests yet |  | Restrict direct derivation to an assembly and recognize exhaustive descendant matches. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-15.0/closed-hierarchies.md) |
| Collection expression arguments | No tests yet |  | Configure collection construction or builder calls using an initial with(...) element. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-15.0/collection-expression-arguments.md) |
| Custom union types | No tests yet |  | Mark suitable classes or structs with UnionAttribute to enable union behavior. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-15.0/unions.md) |
| Extension indexers | No tests yet |  | Declare indexers extending existing types inside extension blocks. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-15.0/extension-indexers.md) |
| Labeled break statements | No tests yet |  | Exit a labeled enclosing loop or switch directly. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-15.0/labeled-break-continue.md) |
| Labeled continue statements | No tests yet |  | Begin the next iteration of a labeled enclosing loop. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-15.0/labeled-break-continue.md) |
| Non-boxing union access pattern | No tests yet |  | Provide HasValue and TryGetValue members for strongly typed union matching. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-15.0/unions.md) |
| Union conversions | No tests yet |  | Convert case-type values implicitly into compatible union types. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-15.0/unions.md) |
| Union declarations | No tests yet |  | Declare types containing one of several case types using union syntax. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-15.0/unions.md) |
| Union exhaustiveness | No tests yet |  | Recognize switches covering every union case type without requiring a fallback. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-15.0/unions.md) |
| Union member providers | No tests yet |  | Define union creation and access members through a nested IUnionMembers interface. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-15.0/unions.md) |
| Union pattern matching | No tests yet |  | Apply supported patterns to a union's contained value. | [proposal](https://github.com/dotnet/csharplang/blob/0df79080bfbd3d0120ad1904ed0a662fd69be6b9/proposals/csharp-15.0/unions.md) |
