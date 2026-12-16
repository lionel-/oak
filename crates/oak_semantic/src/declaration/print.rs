use std::fmt;

use oak_core::identifier::is_dot_dot_n;
use oak_core::identifier::is_valid_symbol;

use crate::declaration::ArgumentEntry;
use crate::declaration::ArgumentRule;
use crate::declaration::Condition;
use crate::declaration::Declaration;
use crate::declaration::EffectEntry;
use crate::declaration::EnvOperand;
use crate::declaration::EnvOperation;
use crate::declaration::Evaluation;
use crate::declaration::FormalRef;
use crate::declaration::Hole;
use crate::declaration::Operand;
use crate::declaration::QualifiedWord;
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
/// declaration. Entries take a canonical form: named entries first, optional
/// arguments at their defaults left out.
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

        let mut first = true;
        for entry in &self.arguments {
            separate(f, &mut first)?;
            self.write_argument(f, entry)?;
        }
        for effect in &self.effects {
            separate(f, &mut first)?;
            self.write_effect(f, effect)?;
        }
        f.write_str("))")
    }
}

fn separate(f: &mut fmt::Formatter<'_>, first: &mut bool) -> fmt::Result {
    if !*first {
        f.write_str(", ")?;
    }
    *first = false;
    Ok(())
}

impl Declaration {
    /// The operand of `Returns()` in declaration syntax. Holes need the
    /// signature to turn their formal references back into names.
    pub fn display_return_type(&self) -> Option<impl fmt::Display + '_> {
        self.effects.iter().find_map(|effect| match effect {
            EffectEntry::Returns(operand) => {
                Some(fmt::from_fn(move |f| self.write_operand(f, operand)))
            },
            _ => None,
        })
    }

    fn write_argument(&self, f: &mut fmt::Formatter<'_>, entry: &ArgumentEntry) -> fmt::Result {
        write!(f, "{} = ", self.formal_text(entry.formal))?;
        if let Some(rule) = &entry.rule {
            match rule {
                ArgumentRule::Evaluation(evaluation) => self.write_evaluation(f, evaluation)?,
                ArgumentRule::Lookup(lookup) => f.write_str(lookup.word())?,
            }
            if entry.ty.is_some() {
                f.write_str(" + ")?;
            }
        }
        if let Some(ty) = &entry.ty {
            write!(f, "{ty}")?;
        }
        Ok(())
    }

    fn write_evaluation(&self, f: &mut fmt::Formatter<'_>, evaluation: &Evaluation) -> fmt::Result {
        match evaluation {
            Evaluation::Quote => f.write_str("Quote"),
            Evaluation::EvalQ {
                envir,
                enclos,
                timing,
            } => {
                let eager = (*timing == EvalTiming::Lazy).then_some("eager = FALSE");
                self.write_word(f, "EvalQ", &[
                    WordPart::Operand(None, envir.as_ref()),
                    WordPart::Operand(Some("enclos"), enclos.as_ref()),
                    WordPart::Text(eager),
                ])
            },
            Evaluation::Bquote { where_env, splice } => self.write_word(f, "Bquote", &[
                WordPart::Operand(Some("where"), where_env.as_ref()),
                WordPart::Operand(Some("splice"), splice.as_ref()),
            ]),
            Evaluation::Substitute { env } => {
                self.write_word(f, "Substitute", &[WordPart::Operand(
                    Some("env"),
                    env.as_ref(),
                )])
            },
            Evaluation::Qualified(word) => self.write_qualified(f, word),
        }
    }

    /// Writes a core word with the parts that are present, bare when none
    /// is.
    fn write_word(
        &self,
        f: &mut fmt::Formatter<'_>,
        word: &str,
        parts: &[WordPart<'_>],
    ) -> fmt::Result {
        f.write_str(word)?;
        let mut first = true;
        for part in parts {
            if !part.is_present() {
                continue;
            }
            f.write_str(if first { "(" } else { ", " })?;
            first = false;
            match part {
                WordPart::Operand(name, Some(operand)) => {
                    if let Some(name) = name {
                        write!(f, "{name} = ")?;
                    }
                    self.write_operand(f, operand)?;
                },
                WordPart::Text(Some(text)) => f.write_str(text)?,
                WordPart::Operand(_, None) | WordPart::Text(None) => {},
            }
        }
        if !first {
            f.write_str(")")?;
        }
        Ok(())
    }

    fn write_effect(&self, f: &mut fmt::Formatter<'_>, effect: &EffectEntry) -> fmt::Result {
        match effect {
            EffectEntry::Attach { package } => {
                f.write_str("Attach(")?;
                self.write_operand(f, package)?;
                f.write_str(")")
            },
            EffectEntry::Source {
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
            EffectEntry::Assign {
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
            EffectEntry::BindingOperator { access } => match access {
                TargetAccess::Write => f.write_str("BindingOperator"),
                TargetAccess::ReadWrite => f.write_str("BindingOperator(read = TRUE)"),
            },
            EffectEntry::Eval {
                expr,
                envir,
                enclos,
            } => self.write_word(f, "Eval", &[
                WordPart::Operand(None, Some(expr)),
                WordPart::Operand(Some("envir"), envir.as_ref()),
                WordPart::Operand(Some("enclos"), enclos.as_ref()),
            ]),
            EffectEntry::PackageName { package } => {
                f.write_str("PackageName(")?;
                self.write_operand(f, package)?;
                f.write_str(")")
            },
            EffectEntry::Combine {
                dots,
                recursive,
                use_names,
            } => self.write_word(f, "Combine", &[
                WordPart::Text(dots.map(|_| "...")),
                WordPart::Operand(Some("recursive"), recursive.as_ref()),
                WordPart::Operand(Some("use.names"), use_names.as_ref()),
            ]),
            EffectEntry::Returns(ty) => {
                f.write_str("Returns(")?;
                self.write_operand(f, ty)?;
                f.write_str(")")
            },
            EffectEntry::Qualified(word) => self.write_qualified(f, word),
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
                self.write_word(f, "Environment", &[WordPart::Operand(None, Some(operand))])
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

    fn write_qualified(&self, f: &mut fmt::Formatter<'_>, word: &QualifiedWord) -> fmt::Result {
        write!(
            f,
            "{}::{}",
            vocabulary_name(&word.package),
            vocabulary_name(&word.name)
        )?;
        if word.arguments.is_empty() {
            return Ok(());
        }
        f.write_str("(")?;
        for (index, argument) in word.arguments.iter().enumerate() {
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

/// A part of a core word's call, which [`Declaration::write_word()`] leaves
/// out when its value is `None`.
enum WordPart<'a> {
    /// An operand, positional when the name is `None`.
    Operand(Option<&'static str>, Option<&'a Operand>),
    /// Text written as is, such as `eager = FALSE` or a bare `...`.
    Text(Option<&'static str>),
}

impl WordPart<'_> {
    fn is_present(&self) -> bool {
        match self {
            WordPart::Operand(_, value) => value.is_some(),
            WordPart::Text(text) => text.is_some(),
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

/// A package, word or argument name, which the parser decodes when it is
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
            TypeExpr::Atomic(kind) => f.write_str(kind.word()),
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
