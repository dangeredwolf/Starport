//! Writes C# declarations for starport-ffi, as UniFFI itself does for Swift.
//!
//! This covers what starport-ffi uses and says so when that is not enough. The part that does not
//! depend on the interface is in `Runtime.cs`.

use std::fmt::Write;

use anyhow::{Context, Result, bail};
use camino::Utf8Path;
use uniffi_bindgen::{
    BindgenLoader, BindgenPaths, ComponentInterface, GlobalConfig,
    interface::{
        Argument, AsType, Callable, Enum, FfiFunction, FfiType, Field, Method, Object, Record, Type,
    },
};

/// Reads the interface out of `library`.
pub fn generate(library: &Utf8Path) -> Result<String> {
    let loader = BindgenLoader::new(BindgenPaths::default(), GlobalConfig::default());
    let metadata = loader.load_metadata(library)?;
    let interfaces = loader.load_cis(library, metadata)?;
    let [mut interface] = <[_; 1]>::try_from(interfaces)
        .map_err(|found| anyhow::anyhow!("expected one interface, not {}", found.len()))?;
    interface.derive_ffi_funcs()?;
    Generator { interface: &interface, out: include_str!("Runtime.cs").replace("\r\n", "\n") }.run()
}

struct Generator<'a> {
    interface: &'a ComponentInterface,
    out: String,
}

macro_rules! line {
    ($self:ident, $($text:tt)*) => { writeln!($self.out, $($text)*)? };
}

impl Generator<'_> {
    fn run(mut self) -> Result<String> {
        for item in self.interface.enum_definitions() {
            self.enumeration(item).with_context(|| item.name().to_owned())?;
        }
        for item in self.interface.record_definitions() {
            self.record(item).with_context(|| item.name().to_owned())?;
        }
        for item in self.interface.object_definitions() {
            let result = match item.has_callback_interface() {
                true => self.foreign(item),
                false => self.object(item),
            };
            result.with_context(|| item.name().to_owned())?;
        }
        line!(self, "\npublic static class Functions\n{{");
        for item in self.interface.function_definitions() {
            self.docs(item.docstring(), 1)?;
            self.function(item.name(), item, "static ", None, item.ffi_func())?;
        }
        line!(self, "}}");
        self.native()?;
        Ok(self.out)
    }

    fn docs(&mut self, docs: Option<&str>, depth: usize) -> Result<()> {
        let Some(docs) = docs else { return Ok(()) };
        let indent = "    ".repeat(depth);
        let docs = docs.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        line!(self, "{indent}/// <summary>");
        for text in docs.lines() {
            line!(self, "{indent}/// {}", text.trim());
        }
        line!(self, "{indent}/// </summary>");
        Ok(())
    }

    // Types with values that are copied.

    fn enumeration(&mut self, item: &Enum) -> Result<()> {
        let name = item.name();
        let is_plain = item.variants().iter().all(|variant| !variant.has_fields());
        line!(self, "");
        self.docs(item.docstring(), 0)?;
        if is_plain {
            line!(self, "public enum {name}\n{{");
            for variant in item.variants() {
                self.docs(variant.docstring(), 1)?;
                line!(self, "    {},", pascal(variant.name()));
            }
            line!(self, "}}");
        } else {
            line!(self, "public abstract record {name}\n{{\n    private {name}() {{ }}");
            for variant in item.variants() {
                line!(self, "");
                self.docs(variant.docstring(), 1)?;
                let (variant, fields) = (pascal(variant.name()), properties(variant.fields())?);
                line!(self, "    public sealed record {variant}({fields}) : {name};");
            }
            line!(self, "}}");
        }

        line!(self, "\ninternal static partial class Codec\n{{");
        line!(
            self,
            "    public static {name} Read{name}(ref Reader reader) => reader.ReadInt32() switch"
        );
        line!(self, "    {{");
        for (index, variant) in item.variants().iter().enumerate() {
            let value = match is_plain {
                true => format!("{name}.{}", pascal(variant.name())),
                false => {
                    let fields = reads(variant.fields())?;
                    format!("new {name}.{}({fields})", pascal(variant.name()))
                }
            };
            line!(self, "        {} => {value},", index + 1);
        }
        line!(
            self,
            "        var other => throw new CoreFailure($\"{name} has no variant {{other}}.\"),"
        );
        line!(self, "    }};\n");
        line!(self, "    public static void Write{name}(Writer writer, {name} value)\n    {{");
        if is_plain {
            line!(self, "        writer.WriteInt32((int)value + 1);");
        } else {
            line!(self, "        switch (value)\n        {{");
            for (index, variant) in item.variants().iter().enumerate() {
                line!(self, "            case {name}.{} it:", pascal(variant.name()));
                line!(self, "                writer.WriteInt32({});", index + 1);
                for field in variant.fields() {
                    let value = format!("it.{}", pascal(field.name()));
                    line!(self, "                {}", write(&field.as_type(), &value, 0)?);
                }
                line!(self, "                break;");
            }
            line!(self, "        }}");
        }
        line!(self, "    }}\n}}");

        if self.interface.is_name_used_as_error(name) {
            let exception = exception(name);
            line!(self, "\npublic sealed partial class {exception}({name} error) : Exception");
            line!(self, "{{\n    public {name} Error {{ get; }} = error;\n");
            line!(self, "    internal static Exception Lift(RustBuffer error) =>");
            line!(self, "        new {exception}(Rust.Lift(error, Codec.Read{name}));\n}}");
        }
        Ok(())
    }

    fn record(&mut self, item: &Record) -> Result<()> {
        let name = item.name();
        line!(self, "");
        self.docs(item.docstring(), 0)?;
        line!(self, "public sealed partial record {name}({})\n{{", properties(item.fields())?);
        for method in item.methods() {
            self.docs(method.docstring(), 1)?;
            let this = lower(&item.as_type(), "this")?;
            self.function(method.name(), method, "", Some(this), method.ffi_func())?;
        }
        line!(self, "}}");
        line!(self, "\ninternal static partial class Codec\n{{");
        line!(self, "    public static {name} Read{name}(ref Reader reader) =>");
        line!(self, "        new {name}({});\n", reads(item.fields())?);
        line!(self, "    public static void Write{name}(Writer writer, {name} value)\n    {{");
        for field in item.fields() {
            let value = format!("value.{}", pascal(field.name()));
            line!(self, "        {}", write(&field.as_type(), &value, 0)?);
        }
        line!(self, "    }}\n}}");
        Ok(())
    }

    // Types that are referred to.

    fn object(&mut self, item: &Object) -> Result<()> {
        let name = item.name();
        let (clone, free) = (item.ffi_object_clone().name(), item.ffi_object_free().name());
        line!(self, "");
        self.docs(item.docstring(), 0)?;
        line!(self, "public sealed class {name}\n{{\n    private readonly ulong handle;\n");
        line!(self, "    internal {name}(ulong handle) => this.handle = handle;\n");
        // Also runs when the constructor has failed.
        line!(self, "    ~{name}()\n    {{");
        line!(
            self,
            "        if (handle != 0) Rust.Do((ref CallStatus status) => Native.{free}(handle, ref status));"
        );
        line!(self, "    }}\n");
        line!(
            self,
            "    /// <summary>For the core to keep.</summary>\n    internal ulong Clone()\n    {{"
        );
        line!(
            self,
            "        var clone = Rust.Do((ref CallStatus status) => Native.{clone}(handle, ref status));"
        );
        line!(self, "        GC.KeepAlive(this);\n        return clone;\n    }}\n");
        for constructor in item.constructors() {
            if constructor.is_async() || !constructor.is_primary_constructor() {
                bail!("constructors other than `new` are not supported");
            }
            self.docs(constructor.docstring(), 1)?;
            let parameters = parameters(&constructor.arguments())?;
            let call = call(constructor.ffi_func(), None, &constructor.arguments())?;
            let error = lift_error(constructor.throws_type())?;
            line!(self, "    public {name}({parameters}) =>");
            line!(self, "        handle = Rust.Do((ref CallStatus status) => {call}{error});\n");
        }
        for method in item.methods() {
            self.docs(method.docstring(), 1)?;
            self.function(method.name(), method, "", Some("Clone()".into()), method.ffi_func())?;
        }
        line!(self, "}}");
        Ok(())
    }

    /// Something that we implement, and the core calls.
    fn foreign(&mut self, item: &Object) -> Result<()> {
        let name = item.name();
        line!(self, "");
        self.docs(item.docstring(), 0)?;
        line!(self, "public interface I{name}\n{{");
        for method in item.methods() {
            let (returned, parameters) = foreign_signature(method)?;
            self.docs(method.docstring(), 1)?;
            line!(self, "    {returned} {}({parameters});", pascal(method.name()));
        }
        line!(self, "}}\n\ninternal static unsafe class {name}Table\n{{");
        line!(self, "    private static readonly HandleMap<I{name}> objects = new();\n");
        line!(self, "    public static ulong Insert(I{name} item) => objects.Insert(item);\n");
        line!(self, "    [StructLayout(LayoutKind.Sequential)]\n    private struct Table\n    {{");
        line!(self, "        public delegate* unmanaged[Cdecl]<ulong, void> Free;");
        line!(self, "        public delegate* unmanaged[Cdecl]<ulong, ulong> Clone;");
        let mut entries = String::from("Free = &Free, Clone = &Clone");
        for (_, method) in item.vtable_methods() {
            let types = foreign_types(&method)?;
            let method = pascal(method.name());
            line!(self, "        public delegate* unmanaged[Cdecl]<{types}, void> {method};");
            write!(entries, ", {method} = &{method}")?;
        }
        line!(self, "    }}\n\n    public static void Register()\n    {{");
        line!(self, "        // The core goes on using this.");
        line!(self, "        var table = (Table*)NativeMemory.Alloc((nuint)sizeof(Table));");
        line!(self, "        *table = new Table {{ {entries} }};");
        line!(self, "        Native.{}((nint)table);\n    }}", item.ffi_init_callback().name());
        const ATTRIBUTE: &str = "    [UnmanagedCallersOnly(CallConvs = [typeof(CallConvCdecl)])]";
        line!(
            self,
            "\n{ATTRIBUTE}\n    private static void Free(ulong handle) => objects.Remove(handle);"
        );
        line!(
            self,
            "\n{ATTRIBUTE}\n    private static ulong Clone(ulong handle) => objects.Clone(handle);"
        );
        // Nothing may be thrown into the core, so all of the work is left to what catches it.
        for (_, method) in item.vtable_methods() {
            let mut declared = String::from("ulong handle");
            let (mut lifted, mut passed) = (String::new(), String::new());
            for argument in method.arguments() {
                let argument_name = camel(argument.name());
                write!(declared, ", {} {argument_name}", foreign_argument(argument)?)?;
                let value = lift(&argument.as_type(), &argument_name)?;
                write!(lifted, "\n            var {argument_name}Value = {value};")?;
                write!(passed, "{argument_name}Value, ")?;
            }
            if !method.is_async() {
                let (name, passed) = (pascal(method.name()), passed.trim_end_matches(", "));
                line!(self, "\n{ATTRIBUTE}\n    private static void {name}(");
                line!(self, "        {declared}, nint returned, CallStatus* status)\n    {{");
                line!(self, "        Rust.Tell(() =>\n        {{{lifted}");
                line!(self, "            objects.Get(handle).{name}({passed});");
                line!(self, "        }}, status);\n    }}");
                continue;
            }
            let (result, lowered) = match method.return_type() {
                Some(Type::Boolean) => ("ForeignFlagResult", String::new()),
                Some(returned) => {
                    ("ForeignResult", format!("value => {}, ", lower(returned, "value")?))
                }
                None => ("ForeignVoidResult", String::new()),
            };
            line!(self, "\n{ATTRIBUTE}\n    private static void {}(", pascal(method.name()));
            line!(
                self,
                "        {declared}, delegate* unmanaged[Cdecl]<ulong, {result}, void> done,"
            );
            line!(self, "        ulong data, ForeignFutureDropped* dropped)\n    {{");
            line!(self, "        Rust.Answer(cancellation =>\n        {{{lifted}");
            line!(
                self,
                "            return objects.Get(handle).{}({passed}cancellation);",
                pascal(method.name())
            );
            line!(self, "        }}, {lowered}done, data, dropped);\n    }}");
        }
        line!(self, "}}");
        Ok(())
    }

    /// `this` is what stands for the object in the call, if there is one.
    fn function(
        &mut self,
        name: &str,
        item: &impl Callable,
        modifiers: &str,
        this: Option<String>,
        ffi: &FfiFunction,
    ) -> Result<()> {
        let name = pascal(name);
        let arguments = item.arguments();
        let (parameters, call) = (parameters(&arguments)?, call(ffi, this, &arguments)?);
        let error = lift_error(item.throws_type())?;
        let returned = item.return_type();
        if !item.is_async() {
            let run = format!("Rust.Do((ref CallStatus status) => {call}{error})");
            let (type_, value) = match returned {
                Some(returned) => (type_name(returned)?, lift(returned, &run)?),
                None => ("void".into(), run),
            };
            line!(
                self,
                "    public {modifiers}{type_} {name}({parameters}) =>\n        {value};\n"
            );
            return Ok(());
        }
        let ffi_type = returned.map(FfiType::from);
        let poll = self.interface.ffi_rust_future_poll(ffi_type.clone());
        let complete = self.interface.ffi_rust_future_complete(ffi_type.clone());
        let free = self.interface.ffi_rust_future_free(ffi_type);
        let finish = format!(
            "Rust.Do((ref CallStatus status) => Native.{}(future, ref status){error})",
            complete.name()
        );
        let (task, finish) = match returned {
            Some(returned) => (
                format!("Task<{}>", type_name(returned)?),
                format!("return {}", lift(returned, &finish)?),
            ),
            None => ("Task".into(), finish),
        };
        line!(self, "    public {modifiers}async {task} {name}({parameters})\n    {{");
        line!(self, "        var future = {call};\n        try\n        {{");
        line!(
            self,
            "            await Rust.Ready(future, Native.{}).ConfigureAwait(false);",
            poll_name(&poll)
        );
        line!(self, "            {finish};\n        }}");
        line!(self, "        finally {{ Native.{}(future); }}\n    }}\n", free.name());
        Ok(())
    }

    /// The functions of the library itself.
    fn native(&mut self) -> Result<()> {
        let interface = self.interface;
        line!(self, "\ninternal static unsafe partial class Native\n{{");
        line!(self, "    private const string Library = \"{}\";\n", interface.crate_name());
        line!(self, "    static Native()\n    {{");
        line!(
            self,
            "        const string problem = \"The core does not fit this version of the app.\";"
        );
        let version = interface.ffi_uniffi_contract_version();
        let expected = interface.uniffi_contract_version();
        line!(
            self,
            "        if ({}() != {expected}) throw new CoreFailure(problem);",
            version.name()
        );
        for (function, checksum) in interface.iter_checksums() {
            line!(self, "        if ({function}() != {checksum}) throw new CoreFailure(problem);");
        }
        for item in interface.object_definitions().iter().filter(|o| o.has_callback_interface()) {
            line!(self, "        {}Table.Register();", item.name());
        }
        line!(self, "    }}");

        let buffers = [
            (
                interface.ffi_rustbuffer_from_bytes(),
                "BufferFromBytes(ForeignBytes bytes",
                "RustBuffer",
            ),
            (interface.ffi_rustbuffer_free(), "FreeBuffer(RustBuffer buffer", "void"),
        ];
        for (function, declaration, returned) in buffers {
            self.import(function.name())?;
            line!(
                self,
                "    public static partial {returned} {declaration}, ref CallStatus status);"
            );
        }
        for function in interface.iter_futures_ffi_function_definitions() {
            let name = function.name();
            if name.contains("_poll_") {
                const CALLBACK: &str = "delegate* unmanaged[Cdecl]<ulong, sbyte, void> callback";
                self.import(name)?;
                line!(
                    self,
                    "    private static partial void {name}(ulong future, {CALLBACK}, ulong data);\n"
                );
                line!(
                    self,
                    "    public static void {}(ulong future, ulong continuation) =>",
                    poll_name(&function)
                );
                line!(self, "        {name}(future, &Rust.Polled, continuation);");
            } else if !name.contains("_cancel_") {
                self.extern_function(&function)?;
            }
        }
        for function in interface.iter_user_ffi_function_definitions() {
            self.extern_function(function)?;
        }
        for function in interface.iter_ffi_function_integrity_checks() {
            self.extern_function(&function)?;
        }
        line!(self, "}}");
        Ok(())
    }

    fn import(&mut self, name: &str) -> Result<()> {
        line!(self, "\n    [LibraryImport(Library, EntryPoint = \"{name}\")]");
        line!(self, "    [UnmanagedCallConv(CallConvs = [typeof(CallConvCdecl)])]");
        Ok(())
    }

    fn extern_function(&mut self, function: &FfiFunction) -> Result<()> {
        let mut parameters = Vec::new();
        for argument in function.arguments() {
            parameters.push(format!("{} {}", ffi_type(&argument.type_())?, camel(argument.name())));
        }
        if function.has_rust_call_status_arg() {
            parameters.push("ref CallStatus status".into());
        }
        let returned = function.return_type().map_or(Ok("void"), ffi_type)?;
        self.import(function.name())?;
        line!(
            self,
            "    public static partial {returned} {}({});",
            function.name(),
            parameters.join(", ")
        );
        Ok(())
    }
}

fn poll_name(poll: &FfiFunction) -> String {
    let kind = poll.name().split("_poll_").last().unwrap_or_default();
    format!("Poll{}", pascal(kind))
}

fn pascal(name: &str) -> String {
    let capitalized = |word: &str| {
        let mut chars = word.chars();
        chars.next().map(|first| first.to_uppercase().chain(chars).collect::<String>())
    };
    name.split('_').filter_map(capitalized).collect()
}

fn camel(name: &str) -> String {
    let name = pascal(name);
    let mut chars = name.chars();
    let name: String = chars.next().into_iter().flat_map(char::to_lowercase).chain(chars).collect();
    // Of all the words that are taken, these are the likely ones.
    let taken =
        ["base", "default", "event", "in", "is", "lock", "new", "object", "out", "params", "ref"];
    if taken.contains(&name.as_str()) { format!("@{name}") } else { name }
}

fn exception(error: &str) -> String {
    format!("{}Exception", error.strip_suffix("Error").unwrap_or(error))
}

fn type_name(type_: &Type) -> Result<String> {
    Ok(match type_ {
        Type::UInt8 => "byte".into(),
        Type::Int8 => "sbyte".into(),
        Type::UInt16 => "ushort".into(),
        Type::Int16 => "short".into(),
        Type::UInt32 => "uint".into(),
        Type::Int32 => "int".into(),
        Type::UInt64 => "ulong".into(),
        Type::Int64 => "long".into(),
        Type::Boolean => "bool".into(),
        Type::String => "string".into(),
        Type::Bytes => "byte[]".into(),
        Type::Timestamp => "DateTimeOffset".into(),
        Type::Object { name, imp, .. } if imp.has_callback_interface() => format!("I{name}"),
        Type::Object { name, .. } | Type::Record { name, .. } | Type::Enum { name, .. } => {
            name.clone()
        }
        Type::Optional { inner_type } => format!("{}?", type_name(inner_type)?),
        Type::Sequence { inner_type } => format!("{}[]", type_name(inner_type)?),
        other => bail!("{other:?} is not supported"),
    })
}

/// How a type is called where its name is part of the name of a method.
fn primitive(type_: &Type) -> Option<&'static str> {
    Some(match type_ {
        Type::UInt8 => "UInt8",
        Type::Int8 => "Int8",
        Type::UInt16 => "UInt16",
        Type::Int16 => "Int16",
        Type::UInt32 => "UInt32",
        Type::Int32 => "Int32",
        Type::UInt64 => "UInt64",
        Type::Int64 => "Int64",
        Type::Boolean => "Boolean",
        Type::String => "String",
        Type::Bytes => "Bytes",
        Type::Timestamp => "Timestamp",
        _ => return None,
    })
}

fn is_number(type_: &Type) -> bool {
    use Type::*;
    matches!(type_, UInt8 | Int8 | UInt16 | Int16 | UInt32 | Int32 | UInt64 | Int64)
}

fn ffi_type(type_: &FfiType) -> Result<&'static str> {
    Ok(match type_ {
        FfiType::UInt8 => "byte",
        FfiType::Int8 => "sbyte",
        FfiType::UInt16 => "ushort",
        FfiType::Int16 => "short",
        FfiType::UInt32 => "uint",
        FfiType::Int32 => "int",
        FfiType::UInt64 | FfiType::Handle => "ulong",
        FfiType::Int64 => "long",
        FfiType::Float32 => "float",
        FfiType::Float64 => "double",
        FfiType::RustBuffer(_) => "RustBuffer",
        FfiType::Reference(_) => "nint",
        other => bail!("{other:?} is not supported"),
    })
}

/// An expression that takes a value of this type from `reader`.
fn read(type_: &Type) -> Result<String> {
    if let Some(name) = primitive(type_) {
        return Ok(format!("reader.Read{name}()"));
    }
    Ok(match type_ {
        Type::Record { name, .. } | Type::Enum { name, .. } => {
            format!("Codec.Read{name}(ref reader)")
        }
        Type::Object { name, imp, .. } if !imp.has_callback_interface() => {
            format!("new {name}(reader.ReadUInt64())")
        }
        Type::Optional { inner_type } => {
            format!("reader.ReadBoolean() ? {} : ({})null", read(inner_type)?, type_name(type_)?)
        }
        Type::Sequence { inner_type } => {
            format!("reader.ReadSequence(static (ref Reader reader) => {})", read(inner_type)?)
        }
        other => bail!("{other:?} is not supported in here"),
    })
}

/// A statement that adds a value of this type to `writer`.
fn write(type_: &Type, value: &str, depth: usize) -> Result<String> {
    if let Some(name) = primitive(type_) {
        return Ok(format!("writer.Write{name}({value});"));
    }
    let inner = format!("inner{depth}");
    Ok(match type_ {
        Type::Record { name, .. } | Type::Enum { name, .. } => {
            format!("Codec.Write{name}(writer, {value});")
        }
        Type::Object { imp, .. } if !imp.has_callback_interface() => {
            format!("writer.WriteUInt64({value}.Clone());")
        }
        Type::Optional { inner_type } => format!(
            "writer.WriteBoolean({value} is not null); {{ if ({value} is {{ }} {inner}) {{ {} }} }}",
            write(inner_type, &inner, depth + 1)?
        ),
        Type::Sequence { inner_type } => format!(
            "writer.WriteInt32({value}.Length); foreach (var {inner} in {value}) {{ {} }}",
            write(inner_type, &inner, depth + 1)?
        ),
        other => bail!("{other:?} is not supported in here"),
    })
}

fn lower(type_: &Type, value: &str) -> Result<String> {
    Ok(match type_ {
        _ if is_number(type_) => value.into(),
        Type::Boolean => format!("(sbyte)({value} ? 1 : 0)"),
        Type::String => format!("Rust.LowerString({value})"),
        Type::Object { name, imp, .. } if imp.has_callback_interface() => {
            format!("{name}Table.Insert({value})")
        }
        Type::Object { .. } => format!("{value}.Clone()"),
        _ => format!(
            "Rust.Lower({value}, static (writer, value) => {{ {} }})",
            write(type_, "value", 0)?
        ),
    })
}

fn lift(type_: &Type, value: &str) -> Result<String> {
    Ok(match type_ {
        _ if is_number(type_) => value.into(),
        Type::Boolean => format!("{value} != 0"),
        Type::String => format!("Rust.LiftString({value})"),
        Type::Object { name, imp, .. } if !imp.has_callback_interface() => {
            format!("new {name}({value})")
        }
        _ => format!("Rust.Lift({value}, static (ref Reader reader) => {})", read(type_)?),
    })
}

fn lift_error(type_: Option<&Type>) -> Result<String> {
    Ok(match type_ {
        None => String::new(),
        Some(Type::Enum { name, .. }) => format!(", {}.Lift", exception(name)),
        Some(other) => bail!("{other:?} is not supported as an error"),
    })
}

fn properties(fields: &[Field]) -> Result<String> {
    let property =
        |field: &Field| Ok(format!("{} {}", type_name(&field.as_type())?, pascal(field.name())));
    Ok(fields.iter().map(property).collect::<Result<Vec<_>>>()?.join(", "))
}

fn reads(fields: &[Field]) -> Result<String> {
    let fields = fields.iter().map(|field| read(&field.as_type())).collect::<Result<Vec<_>>>()?;
    Ok(fields.join(", "))
}

fn parameters(arguments: &[&Argument]) -> Result<String> {
    let parameter = |a: &&Argument| Ok(format!("{} {}", type_name(&a.as_type())?, camel(a.name())));
    Ok(arguments.iter().map(parameter).collect::<Result<Vec<_>>>()?.join(", "))
}

/// The call itself, with everything converted that goes into it.
fn call(ffi: &FfiFunction, this: Option<String>, arguments: &[&Argument]) -> Result<String> {
    let mut passed: Vec<_> = this.into_iter().collect();
    for argument in arguments {
        passed.push(lower(&argument.as_type(), &camel(argument.name()))?);
    }
    if ffi.has_rust_call_status_arg() {
        passed.push("ref status".into());
    }
    Ok(format!("Native.{}({})", ffi.name(), passed.join(", ")))
}

// Methods of ours that the core calls.

fn foreign_signature(method: &Method) -> Result<(String, String)> {
    if method.throws() || !method.is_async() && method.return_type().is_some() {
        bail!("{} would have to be async, and never fail", method.name());
    }
    if !method.is_async() {
        return Ok(("void".into(), parameters(&method.arguments())?));
    }
    let returned = match method.return_type() {
        Some(returned) => format!("Task<{}>", type_name(returned)?),
        None => "Task".into(),
    };
    let mut parameters = parameters(&method.arguments())?;
    if !parameters.is_empty() {
        parameters.push_str(", ");
    }
    Ok((returned, parameters + "CancellationToken cancellation"))
}

fn foreign_argument(argument: &Argument) -> Result<&'static str> {
    ffi_type(&FfiType::from(&argument.as_type()))
}

fn foreign_types(method: &Method) -> Result<String> {
    let done = match method.return_type().map(FfiType::from) {
        Some(FfiType::RustBuffer(_)) => "delegate* unmanaged[Cdecl]<ulong, ForeignResult, void>",
        Some(FfiType::Int8) => "delegate* unmanaged[Cdecl]<ulong, ForeignFlagResult, void>",
        None => "delegate* unmanaged[Cdecl]<ulong, ForeignVoidResult, void>",
        _ => bail!("{} has to return nothing, a flag, or what goes into a buffer", method.name()),
    };
    let mut types = vec!["ulong"];
    for argument in method.arguments() {
        types.push(foreign_argument(argument)?);
    }
    match method.is_async() {
        true => types.extend([done, "ulong", "ForeignFutureDropped*"]),
        false => types.extend(["nint", "CallStatus*"]),
    }
    Ok(types.join(", "))
}
