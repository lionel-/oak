use std::fmt;

use oak_core::identifier::is_dot_dot_n;
use oak_core::identifier::is_valid_symbol;

use crate::declaration::Condition;
use crate::declaration::Declaration;
use crate::declaration::EnvOperand;
use crate::declaration::EnvOperation;
use crate::declaration::FormalRef;
use crate::declaration::Hole;
use crate::declaration::LookupEnvir;
use crate::declaration::LookupOperation;
use crate::declaration::Operand;
use crate::declaration::Operation;
use crate::declaration::QualifiedOperation;
use crate::declaration::Statement;
use crate::declaration::Tag;
use crate::declaration::TypeExpr;
use crate::effects::DirWalk;
use crate::effects::SourceTarget;
use crate::effects::TargetAccess;
use crate::semantic_index::EvalTiming;
use crate::signature;
use crate::signature::FormalDefault;
use crate::value::Value;
use crate::value_eval::parse_decimal;

/// A default the IR doesn't interpret has no text in it, so it is written as
/// this call, which reads back as an uninterpreted default.
const UNINTERPRETED_DEFAULT: &str = "uninterpreted()";

/// Writes the declaration as a function literal that
/// [`parse_declaration()`](super::parse_declaration()) reads back to an equal
/// declaration. Named entries come first, then the block, on one line, with
/// optional arguments at their defaults left out.
impl fmt::Display for Declaration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("function(")?;
        for (index, formal) in self.signature.formals().iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            f.write_str(&formal_symbol(formal.name()))?;
            match formal.default() {
                None => {},
                Some(FormalDefault::Value(value)) => write!(f, " = {}", DisplayValue(value))?,
                Some(FormalDefault::Environment(operation)) => {
                    write!(f, " = {}", DisplayEnv(operation))?
                },
                Some(FormalDefault::Uninterpreted) => write!(f, " = {UNINTERPRETED_DEFAULT}")?,
            }
        }
        f.write_str(") declare(oak(")?;

        for (index, entry) in self.arguments.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{} = ", self.formal_text(entry.formal))?;
            if let Some(Tag::PackageName) = entry.tag {
                f.write_str("PackageName")?;
                if entry.ty.is_some() {
                    f.write_str(" + ")?;
                }
            }
            if let Some(ty) = &entry.ty {
                write!(f, "{ty}")?;
            }
        }
        if !self.statements.is_empty() {
            if !self.arguments.is_empty() {
                f.write_str(", ")?;
            }
            f.write_str("{ ")?;
            for (index, statement) in self.statements.iter().enumerate() {
                if index > 0 {
                    f.write_str("; ")?;
                }
                self.write_statement(f, statement)?;
            }
            f.write_str(" }")?;
        }
        f.write_str("))")
    }
}

impl Declaration {
    /// The operand of a `Returns()` that holds no operation, in declaration
    /// syntax (see `Declaration::return_operand()`). Holes need the
    /// signature to turn their formal references back into names.
    pub fn display_return_type(&self) -> Option<impl fmt::Display + '_> {
        let operand = self.return_operand()?;
        Some(fmt::from_fn(move |f| self.write_operand(f, operand)))
    }

    fn write_statement(&self, f: &mut fmt::Formatter<'_>, statement: &Statement) -> fmt::Result {
        match statement {
            Statement::Returns(operand) => {
                f.write_str("Returns(")?;
                self.write_operand(f, operand)?;
                f.write_str(")")
            },
            Statement::ReturnEarly(operand) => {
                f.write_str("ReturnEarly(")?;
                self.write_operand(f, operand)?;
                f.write_str(")")
            },
            Statement::Operation { operation, returns } => {
                if let Operation::Lookup {
                    lookup: LookupOperation::GetFunction { .. },
                    formal,
                } = operation
                {
                    write!(f, "if (.(is.character({}))) ", self.formal_text(*formal))?;
                }
                if *returns {
                    f.write_str("Returns(")?;
                }
                self.write_operation(f, operation)?;
                if *returns {
                    f.write_str(")")?;
                }
                Ok(())
            },
        }
    }

    /// Writes a core operation with the parts that are present, bare when
    /// none is.
    fn write_call(
        &self,
        f: &mut fmt::Formatter<'_>,
        name: &str,
        parts: &[CallPart<'_>],
    ) -> fmt::Result {
        f.write_str(name)?;
        let mut first = true;
        for part in parts {
            if !part.is_present() {
                continue;
            }
            f.write_str(if first { "(" } else { ", " })?;
            first = false;
            match part {
                CallPart::Operand(name, Some(operand)) => {
                    if let Some(name) = name {
                        write!(f, "{name} = ")?;
                    }
                    self.write_operand(f, operand)?;
                },
                CallPart::Text(Some(text)) => f.write_str(text)?,
                CallPart::Operand(_, None) | CallPart::Text(None) => {},
            }
        }
        if !first {
            f.write_str(")")?;
        }
        Ok(())
    }

    fn write_operation(&self, f: &mut fmt::Formatter<'_>, operation: &Operation) -> fmt::Result {
        match operation {
            Operation::Attach { package } => {
                f.write_str("Attach(")?;
                self.write_operand(f, package)?;
                f.write_str(")")
            },
            Operation::Source {
                path,
                envir,
                target,
            } => {
                f.write_str("Source(")?;
                self.write_operand(f, path)?;
                f.write_str(", envir = ")?;
                self.write_operand(f, envir)?;
                let (target, walk) = match target {
                    SourceTarget::File => (None, DirWalk::Shallow),
                    SourceTarget::Dir(walk) => (Some("dir"), *walk),
                    SourceTarget::FileOrDir(walk) => (Some("file_or_dir"), *walk),
                };
                if let Some(target) = target {
                    write!(f, ", target = \"{target}\"")?;
                }
                if walk == DirWalk::Recursive {
                    f.write_str(", recursive = TRUE")?;
                }
                f.write_str(")")
            },
            Operation::Assign {
                name,
                value,
                envir,
                value_envir,
                inherits,
            } => {
                f.write_str("Assign(")?;
                self.write_operand(f, name)?;
                f.write_str(", ")?;
                self.write_operand(f, value)?;
                f.write_str(", envir = ")?;
                self.write_operand(f, envir)?;
                if let Some(value_envir) = value_envir {
                    f.write_str(", value_envir = ")?;
                    self.write_operand(f, value_envir)?;
                }
                if let Some(inherits) = inherits {
                    f.write_str(", inherits = ")?;
                    self.write_operand(f, inherits)?;
                }
                f.write_str(")")
            },
            Operation::BindingOperator { access } => match access {
                TargetAccess::Write => f.write_str("BindingOperator"),
                TargetAccess::ReadWrite => f.write_str("BindingOperator(read = TRUE)"),
            },
            Operation::Eval {
                expr,
                envir,
                enclos,
                timing,
            } => {
                let expr = Operand::Hole(expr.clone());
                let eager = (*timing == EvalTiming::Lazy).then_some("eager = FALSE");
                self.write_call(f, "Eval", &[
                    CallPart::Operand(None, Some(&expr)),
                    CallPart::Operand(Some("envir"), envir.as_ref()),
                    CallPart::Operand(Some("enclos"), enclos.as_ref()),
                    CallPart::Text(eager),
                ])
            },
            Operation::Bquote {
                expr,
                where_env,
                splice,
            } => {
                let expr = Operand::Hole(Hole::Substitute(*expr));
                self.write_call(f, "Bquote", &[
                    CallPart::Operand(None, Some(&expr)),
                    CallPart::Operand(Some("where"), where_env.as_ref()),
                    CallPart::Operand(Some("splice"), splice.as_ref()),
                ])
            },
            Operation::Substitute { expr, env } => {
                let expr = Operand::Hole(Hole::Substitute(*expr));
                self.write_call(f, "Substitute", &[
                    CallPart::Operand(None, Some(&expr)),
                    CallPart::Operand(Some("env"), env.as_ref()),
                ])
            },
            Operation::Lookup { lookup, formal } => {
                write!(
                    f,
                    "{}(.({})",
                    lookup.kind().name(),
                    self.formal_text(*formal)
                )?;
                match lookup {
                    LookupOperation::GetFunction {
                        envir: Some(LookupEnvir::Operand(envir)),
                    } => {
                        f.write_str(", envir = ")?;
                        self.write_operand(f, envir)?;
                    },
                    LookupOperation::GetFunction {
                        envir: Some(LookupEnvir::Namespace(name)),
                    } => {
                        write!(f, ", envir = .(asNamespace({}))", string_literal(name))?;
                    },
                    LookupOperation::GetFunction { envir: None } |
                    LookupOperation::Get |
                    LookupOperation::MatchFun => {},
                }
                f.write_str(")")
            },
            Operation::Combine {
                dots,
                recursive,
                use_names,
            } => self.write_call(f, "Combine", &[
                CallPart::Text(dots.map(|_| "...")),
                CallPart::Operand(Some("recursive"), recursive.as_ref()),
                CallPart::Operand(Some("use.names"), use_names.as_ref()),
            ]),
            Operation::ForwardCallerArguments => self.write_call(f, "ForwardCallerArguments", &[]),
            Operation::Hole(hole) => self.write_hole(f, hole),
            Operation::Qualified(operation) => self.write_qualified(f, operation),
        }
    }

    fn write_operand(&self, f: &mut fmt::Formatter<'_>, operand: &Operand) -> fmt::Result {
        match operand {
            Operand::Hole(hole) => self.write_hole(f, hole),
            Operand::If {
                condition,
                then,
                otherwise,
            } => {
                match condition {
                    Condition::Force(formal) => {
                        write!(f, "if (.({})) ", self.formal_text(*formal))?
                    },
                    Condition::Predicate(predicate, formal) => write!(
                        f,
                        "if (.({}({}))) ",
                        predicate.name(),
                        self.formal_text(*formal)
                    )?,
                    Condition::Missing(formal) => {
                        write!(f, "if (.(missing({}))) ", self.formal_text(*formal))?
                    },
                }
                // Without parentheses, an `if` in the `then` branch would take
                // the `else` that follows.
                if matches!(**then, Operand::If { .. }) {
                    f.write_str("(")?;
                    self.write_operand(f, then)?;
                    f.write_str(")")?;
                } else {
                    self.write_operand(f, then)?;
                }
                if let Some(otherwise) = otherwise {
                    f.write_str(" else ")?;
                    self.write_operand(f, otherwise)?;
                }
                Ok(())
            },
            Operand::Type(TypeExpr::Environment(Some(operand))) => {
                self.write_call(f, "Environment", &[CallPart::Operand(None, Some(operand))])
            },
            Operand::Type(ty) => write!(f, "{ty}"),
        }
    }

    fn write_hole(&self, f: &mut fmt::Formatter<'_>, hole: &Hole) -> fmt::Result {
        match hole {
            Hole::Force(formal) => write!(f, ".({})", self.formal_text(*formal)),
            Hole::Substitute(formal) => write!(f, ".(substitute({}))", self.formal_text(*formal)),
            Hole::Environment(EnvOperand::Operation(operation)) => {
                write!(f, ".({})", DisplayEnv(operation))
            },
            Hole::Environment(EnvOperand::CallerOf) => f.write_str(".(parent.frame(2))"),
            Hole::Environment(EnvOperand::NewWithParent(formal)) => {
                write!(f, ".(new.env(parent = {}))", self.formal_text(*formal))
            },
        }
    }

    fn write_qualified(
        &self,
        f: &mut fmt::Formatter<'_>,
        operation: &QualifiedOperation,
    ) -> fmt::Result {
        write!(
            f,
            "{}::{}",
            vocabulary_name(&operation.package),
            vocabulary_name(&operation.name)
        )?;
        if operation.arguments.is_empty() {
            return Ok(());
        }
        f.write_str("(")?;
        for (index, argument) in operation.arguments.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            if let Some(name) = &argument.name {
                write!(f, "{} = ", vocabulary_name(name))?;
            }
            self.write_operand(f, &argument.value)?;
        }
        f.write_str(")")
    }

    fn formal_text(&self, formal: FormalRef) -> String {
        formal_symbol(self.formal(formal).name())
    }
}

/// A part of a core operation's call, which [`Declaration::write_call()`]
/// leaves out when its value is `None`.
enum CallPart<'a> {
    /// An operand, positional when the name is `None`.
    Operand(Option<&'static str>, Option<&'a Operand>),
    /// Text written as is, such as `eager = FALSE` or a bare `...`.
    Text(Option<&'static str>),
}

impl CallPart<'_> {
    fn is_present(&self) -> bool {
        match self {
            CallPart::Operand(_, value) => value.is_some(),
            CallPart::Text(text) => text.is_some(),
        }
    }
}

/// Unlike a header, a hole or `missing()` needs `..1` as an identifier,
/// not a dots accessor. Use the same spelling throughout the declaration.
fn formal_symbol(name: &str) -> String {
    if is_dot_dot_n(name) {
        format!("`{name}`")
    } else {
        signature::formal_symbol(name)
    }
}

/// A package, operation or argument name, which the parser decodes when it is
/// written as a string. A name that isn't a valid symbol is written as a
/// string literal, which reads back to the same name whatever characters it
/// holds.
fn vocabulary_name(name: &str) -> String {
    match is_valid_symbol(name) {
        true => name.to_string(),
        false => string_literal(name),
    }
}

impl fmt::Display for TypeExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TypeExpr::Never => f.write_str("Never"),
            TypeExpr::Environment(_) => f.write_str("Environment"),
            TypeExpr::Atomic(kind) => f.write_str(kind.type_name()),
        }
    }
}

struct DisplayEnv<'a>(&'a EnvOperation);

impl fmt::Display for DisplayEnv<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            EnvOperation::ParentFrame => f.write_str("parent.frame()"),
            EnvOperation::GlobalEnv => f.write_str("globalenv()"),
            EnvOperation::Environment => f.write_str("environment()"),
            EnvOperation::NewEnv { parent } => match **parent {
                EnvOperation::Environment => f.write_str("new.env()"),
                _ => write!(f, "new.env(parent = {})", DisplayEnv(parent)),
            },
        }
    }
}

/// An R literal for a formal's default. The parser interprets only
/// length-one literals and `NULL`; other lengths are written with `c()` and
/// read back as uninterpreted.
struct DisplayValue<'a>(&'a Value);

impl fmt::Display for DisplayValue<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let elements: Vec<String> = match self.0 {
            Value::Null => return f.write_str("NULL"),
            Value::Logical(elements) => elements
                .iter()
                .map(|element| match element {
                    Some(true) => String::from("TRUE"),
                    Some(false) => String::from("FALSE"),
                    None => String::from("NA"),
                })
                .collect(),
            Value::Integer(elements) => elements
                .iter()
                .map(|element| match element {
                    Some(number) => format!("{number}L"),
                    None => String::from("NA_integer_"),
                })
                .collect(),
            Value::Double(elements) => elements
                .iter()
                .map(|element| match element {
                    None => String::from("NA_real_"),
                    Some(number) => {
                        let number = number.get();
                        if number.is_nan() {
                            String::from("NaN")
                        } else if number.is_infinite() {
                            String::from(if number > 0.0 { "Inf" } else { "-Inf" })
                        } else {
                            double_literal(number)
                        }
                    },
                })
                .collect(),
            Value::Character(elements) => elements
                .iter()
                .map(|element| match element {
                    Some(text) => string_literal(text),
                    None => String::from("NA_character_"),
                })
                .collect(),
        };
        match elements.as_slice() {
            [only] => f.write_str(only),
            _ => write!(f, "c({})", elements.join(", ")),
        }
    }
}

/// A decimal literal that `literal_value()` reads back as exactly `number`,
/// a finite double.
///
/// `parse_decimal()` accepts at most 15 significant digits with a scale
/// between -22 and 22, so Rust's shortest form doesn't always qualify: the
/// `10e22` of a default prints as `1e23`, whose scale is 23. Every double
/// `literal_value()` produces came from such a literal, so writing it with
/// that literal's digit count gives back its digits and scale. Trying digit
/// counts from 1 to 15 finds the shortest form that reads back. Trailing
/// zeros lower the scale into range (`10e22`) and count as digits.
fn double_literal(number: f64) -> String {
    let sign = if number.is_sign_negative() { "-" } else { "" };
    let magnitude = number.abs();
    for precision in 0_usize..15 {
        let scientific = format!("{magnitude:.precision$e}");
        let Some((mantissa, exponent)) = scientific.split_once('e') else {
            continue;
        };
        let (Ok(exponent), Ok(fraction_digits)) =
            (exponent.parse::<i64>(), i64::try_from(precision))
        else {
            continue;
        };
        let mut digits = mantissa.replace('.', "");
        let mut scale = exponent - fraction_digits;
        if scale > 22 {
            let padding = usize::try_from(scale - 22).unwrap_or(usize::MAX).min(16);
            digits.push_str(&"0".repeat(padding));
            scale = 22;
        }
        let text = decimal_text(&digits, scale);
        if parse_decimal(&text).is_some_and(|parsed| parsed.to_bits() == magnitude.to_bits()) {
            return format!("{sign}{text}");
        }
    }
    format!("{sign}{magnitude:?}")
}

/// `digits` times ten to the power `scale`, as plain decimal text when that
/// is short, else in exponent form.
fn decimal_text(digits: &str, scale: i64) -> String {
    let len = i64::try_from(digits.len()).unwrap_or(i64::MAX);
    if (0..=3).contains(&scale) {
        let zeros = usize::try_from(scale).unwrap_or(0);
        return format!("{digits}{}", "0".repeat(zeros));
    }
    if scale < 0 && -scale < len {
        let point = usize::try_from(len + scale).unwrap_or(0);
        return format!("{}.{}", &digits[..point], &digits[point..]);
    }
    if scale < 0 && -scale - len <= 3 {
        let zeros = usize::try_from(-scale - len).unwrap_or(0);
        return format!("0.{}{digits}", "0".repeat(zeros));
    }
    format!("{digits}e{scale}")
}

/// A double-quoted R string literal whose value is `text`.
fn string_literal(text: &str) -> String {
    let mut literal = String::from("\"");
    for character in text.chars() {
        match character {
            '\\' => literal.push_str("\\\\"),
            '"' => literal.push_str("\\\""),
            '\n' => literal.push_str("\\n"),
            '\r' => literal.push_str("\\r"),
            '\t' => literal.push_str("\\t"),
            control if control.is_control() => {
                literal.push_str(&format!("\\u{{{:x}}}", u32::from(control)));
            },
            other => literal.push(other),
        }
    }
    literal.push('"');
    literal
}
