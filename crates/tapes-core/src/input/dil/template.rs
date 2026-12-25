//! Bounded DIL template bindings, `{#each}` expansion, and scalar expression
//! evaluation.

use std::collections::HashMap;

use serde_json::{json, Value};

pub(super) const MAX_EACH_ITEMS: usize = 128;
pub(super) const MAX_EACH_DEPTH: usize = 8;
pub(super) const MAX_EACH_TOTAL_ITERATIONS: usize = 4_096;
const MAX_ARITH_DEPTH: usize = 64;
const MAX_EXPANDED_BYTES: usize = 512 * 1024;

#[derive(Default)]
pub(super) struct DilEnv {
    pub(super) arrays: HashMap<String, Vec<Value>>,
    pub(super) scalars: HashMap<String, Value>,
}

pub(super) fn extract_body_bindings(input: &str) -> (String, DilEnv) {
    let mut env = DilEnv::default();
    if !input.contains("{@body ") {
        return (input.to_owned(), env);
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(rel) = input[cursor..].find("{@body ") {
        let start = cursor + rel;
        out.push_str(&input[cursor..start]);
        let Some(end) = find_matching_brace(input, start) else {
            out.push_str(&input[start..]);
            return (out, env);
        };
        let body = input[start + "{@body ".len()..end].trim();
        parse_body_binding(body, &mut env);
        cursor = end + 1;
    }
    out.push_str(&input[cursor..]);
    (out, env)
}

fn parse_body_binding(body: &str, env: &mut DilEnv) {
    let Some(rest) = body.strip_prefix("const ") else {
        return;
    };
    let rest = rest.trim();
    // `const [selected, setSelected] = DIL.useState("Semnema")`
    if let Some(after_bracket) = rest.strip_prefix('[') {
        if let Some(close) = after_bracket.find(']') {
            let var_name = after_bracket[..close]
                .split(',')
                .next()
                .map(str::trim)
                .unwrap_or("");
            if !var_name.is_empty() {
                if let Some(call_pos) = rest.find("useState(") {
                    let arg = rest[call_pos + "useState(".len()..].trim();
                    let arg = arg.strip_suffix(')').unwrap_or(arg).trim();
                    if let Ok(value) = serde_json::from_str::<Value>(arg) {
                        env.scalars.insert(var_name.to_owned(), value);
                    }
                }
            }
        }
        return;
    }
    // `const names = [...]`
    if let Some((lhs, rhs)) = rest.split_once('=') {
        let name = lhs.trim();
        let rhs = rhs.trim().trim_end_matches(';').trim();
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            if let Ok(Value::Array(items)) = parse_js_like_json(rhs) {
                env.arrays.insert(
                    name.to_owned(),
                    items.into_iter().take(MAX_EACH_ITEMS).collect(),
                );
            } else if let Ok(value) = parse_js_like_json(rhs) {
                env.scalars.insert(name.to_owned(), value);
            }
        }
    }
}

/// Parse JSON or slightly relaxed JS object/array literals (unquoted identifier keys).
pub(super) fn parse_js_like_json(input: &str) -> Result<Value, ()> {
    if let Ok(value) = serde_json::from_str::<Value>(input) {
        return Ok(value);
    }
    let normalized = quote_unquoted_js_keys(input);
    serde_json::from_str::<Value>(&normalized).map_err(|_| ())
}

pub(super) fn quote_unquoted_js_keys(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len() + 32);
    let mut i = 0;
    let mut in_string = false;
    let mut string_quote = b'"';
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                let ch = input[i..].chars().next().unwrap();
                out.push(ch);
                escaped = false;
                i += ch.len_utf8();
                continue;
            }
            if b == b'\\' {
                out.push('\\');
                escaped = true;
                i += 1;
                continue;
            }
            if b == string_quote {
                in_string = false;
                out.push('"');
                i += 1;
                continue;
            }
            if b == b'"' && string_quote == b'\'' {
                out.push_str("\\\"");
                i += 1;
                continue;
            }
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_string = true;
            string_quote = b;
            out.push('"');
            i += 1;
            continue;
        }
        // Check for trailing comma before `]` or `}`
        if b == b',' {
            let mut look = i + 1;
            while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            if look < bytes.len() && matches!(bytes[look], b']' | b'}') {
                i += 1;
                continue;
            }
        }
        // Quote bare JS object keys immediately following `{` or `,`
        if (b.is_ascii_alphabetic() || b == b'_')
            && out
                .trim_end()
                .bytes()
                .last()
                .is_some_and(|prev| matches!(prev, b'{' | b','))
        {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let mut look = i;
            while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            if look < bytes.len() && bytes[look] == b':' {
                out.push('"');
                out.push_str(&input[start..i]);
                out.push('"');
            } else {
                out.push_str(&input[start..i]);
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub(super) fn find_matching_brace(input: &str, open_pos: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    if bytes.get(open_pos) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string: Option<u8> = None;
    let mut escaped = false;
    let mut i = open_pos;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(quote) = in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == quote {
                in_string = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => in_string = Some(b),
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

pub(super) fn expand_each_blocks(
    input: &str,
    env: &DilEnv,
    depth: usize,
    remaining_iterations: &mut usize,
) -> String {
    if depth >= MAX_EACH_DEPTH || *remaining_iterations == 0 || !input.contains("{#each ") {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find("{#each ") {
        if *remaining_iterations == 0 {
            break;
        }
        let start = cursor + rel;
        out.push_str(&input[cursor..start]);
        let Some(header_end) = find_matching_brace(input, start) else {
            out.push_str(&input[start..]);
            return out;
        };
        let header = input[start + "{#each ".len()..header_end].trim();
        let Some((body_end, close_end)) = find_matching_each_end(input, header_end + 1) else {
            out.push_str(&input[start..]);
            return out;
        };
        let body = &input[header_end + 1..body_end];
        let expanded = expand_one_each(header, body, env, depth, remaining_iterations);
        if out.len().saturating_add(expanded.len()) > MAX_EXPANDED_BYTES {
            out.push_str(&input[start..close_end]);
        } else {
            out.push_str(&expanded);
        }
        cursor = close_end;
    }
    out.push_str(&input[cursor..]);
    out
}

fn find_matching_each_end(input: &str, from: usize) -> Option<(usize, usize)> {
    let mut depth = 1usize;
    let mut pos = from;
    while pos < input.len() {
        let next_open = input[pos..].find("{#each ").map(|o| pos + o);
        let next_close = input[pos..].find("{/each}").map(|c| pos + c);
        match (next_open, next_close) {
            (_, None) => return None,
            (Some(o), Some(c)) if o < c => {
                depth += 1;
                pos = o + "{#each ".len();
            }
            (_, Some(c)) => {
                depth -= 1;
                if depth == 0 {
                    return Some((c, c + "{/each}".len()));
                }
                pos = c + "{/each}".len();
            }
        }
    }
    None
}

fn expand_one_each(
    header: &str,
    body: &str,
    env: &DilEnv,
    depth: usize,
    remaining_iterations: &mut usize,
) -> String {
    let Some((expr_str, binding_str)) = header.rsplit_once(" as ") else {
        return format!("{{#each {header}}}{body}{{/each}}");
    };
    let expr_str = expr_str.trim();
    let items: Vec<Value> = if let Some(bound) = env.arrays.get(expr_str) {
        bound.clone()
    } else if let Ok(Value::Array(parsed)) = parse_js_like_json(expr_str) {
        parsed
    } else {
        return format!("{{#each {header}}}{body}{{/each}}");
    };
    let mut binding_parts = binding_str.split(',').map(str::trim);
    let item_var = binding_parts.next().unwrap_or("");
    let index_var = binding_parts.next().filter(|s| !s.is_empty());
    if item_var.is_empty() {
        return format!("{{#each {header}}}{body}{{/each}}");
    }

    let mut out = String::new();
    for (idx, item) in items.into_iter().take(MAX_EACH_ITEMS).enumerate() {
        if *remaining_iterations == 0 {
            break;
        }
        *remaining_iterations -= 1;
        let mut local = HashMap::new();
        for (k, v) in &env.scalars {
            local.insert(k.clone(), v.clone());
        }
        local.insert(item_var.to_owned(), item);
        if let Some(ivar) = index_var {
            local.insert(ivar.to_owned(), json!(idx));
        }
        let nested_env = DilEnv {
            arrays: env.arrays.clone(),
            scalars: local.clone(),
        };
        let step_body = expand_each_blocks(body, &nested_env, depth + 1, remaining_iterations);
        let rendered = substitute_template_expressions(&step_body, &local, &env.arrays);
        if out.len().saturating_add(rendered.len()) > MAX_EXPANDED_BYTES {
            break;
        }
        out.push_str(&rendered);
    }
    out
}

pub(super) fn substitute_scalar_expressions(input: &str, env: &DilEnv) -> String {
    substitute_template_expressions(input, &env.scalars, &env.arrays)
}

/// Replace `{expr}` template interpolations (including JSX attributes `attr={expr}`
/// and template strings `` {`M${x+51} 175`} ``) when evaluable against `vars`.
fn substitute_template_expressions(
    input: &str,
    vars: &HashMap<String, Value>,
    arrays: &HashMap<String, Vec<Value>>,
) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let bytes = input.as_bytes();
    while cursor < bytes.len() {
        let Some(rel) = input[cursor..].find('{') else {
            out.push_str(&input[cursor..]);
            break;
        };
        let open = cursor + rel;
        out.push_str(&input[cursor..open]);
        // Skip double braces `{{...}}` (e.g., `<Chart content={{...}}/>` or `border={{...}}`).
        if bytes.get(open + 1) == Some(&b'{') {
            if let Some(close) = find_matching_brace(input, open) {
                out.push_str(&input[open..=close]);
                cursor = close + 1;
                continue;
            }
        }
        let Some(close) = find_matching_brace(input, open) else {
            out.push('{');
            cursor = open + 1;
            continue;
        };
        let expr = input[open + 1..close].trim();
        let is_attr = out.ends_with('=');
        if let Some(evaluated) = eval_dil_expr(expr, vars, arrays) {
            if is_attr {
                out.push('"');
                out.push_str(&escape_xml_attr(&evaluated));
                out.push('"');
            } else {
                out.push_str(&evaluated);
            }
        } else {
            out.push_str(&input[open..=close]);
        }
        cursor = close + 1;
    }
    out
}

pub(super) fn eval_dil_expr(
    expr: &str,
    vars: &HashMap<String, Value>,
    arrays: &HashMap<String, Vec<Value>>,
) -> Option<String> {
    let expr = expr.trim();
    if expr.is_empty() || expr.starts_with('#') || expr.starts_with('/') || expr.starts_with('@') {
        return None;
    }
    // Template literal: `` `M${x+51} 175 V191` ``
    if expr.starts_with('`') && expr.ends_with('`') && expr.len() >= 2 {
        let inner = &expr[1..expr.len() - 1];
        let mut out = String::new();
        let mut cursor = 0usize;
        while let Some(rel) = inner[cursor..].find("${") {
            let start = cursor + rel;
            out.push_str(&inner[cursor..start]);
            let close = find_matching_brace(inner, start + 1)?;
            let sub = &inner[start + 2..close];
            let value = eval_dil_expr(sub, vars, arrays)?;
            out.push_str(&value);
            cursor = close + 1;
        }
        out.push_str(&inner[cursor..]);
        return Some(out);
    }
    // Simple `arr.find(x=>x.field===var).out_field` used in interactive DIL widgets
    if let Some(value) = eval_find_expr(expr, vars, arrays) {
        return Some(value);
    }
    // Simple `.toLowerCase()` / `.toUpperCase()` suffix
    if let Some(base) = expr.strip_suffix(".toLowerCase()") {
        return eval_dil_expr(base, vars, arrays).map(|s| s.to_lowercase());
    }
    if let Some(base) = expr.strip_suffix(".toUpperCase()") {
        return eval_dil_expr(base, vars, arrays).map(|s| s.to_uppercase());
    }
    // Direct variable / property / index access (`x`, `n.name`, `item[0]`)
    if let Some(value) = resolve_var_path(expr, vars) {
        return Some(value_to_display(&value));
    }
    // Simple arithmetic expression involving numbers and bound numeric variables
    if expr.bytes().any(|b| matches!(b, b'+' | b'-' | b'*' | b'/')) {
        let mut parser = ArithParser {
            input: expr.as_bytes(),
            pos: 0,
            depth: 0,
            vars,
        };
        if let Some(num) = parser.parse_expr() {
            parser.skip_ws();
            if parser.pos == parser.input.len() {
                return Some(format_number(num));
            }
        }
    }
    None
}

fn eval_find_expr(
    expr: &str,
    vars: &HashMap<String, Value>,
    arrays: &HashMap<String, Vec<Value>>,
) -> Option<String> {
    let find_pos = expr.find(".find(")?;
    let arr_name = expr[..find_pos].trim();
    let items = arrays.get(arr_name)?;
    let rest = &expr[find_pos + ".find(".len()..];
    let close_paren = rest.find(')')?;
    let predicate = rest[..close_paren].trim();
    let tail = rest[close_paren + 1..].trim();
    let out_field = tail.strip_prefix('.')?.trim();
    let (param, body) = predicate.split_once("=>")?;
    let param = param.trim().trim_matches(|c| c == '(' || c == ')').trim();
    let (lhs, rhs) = body.split_once("===")?;
    let key_field = lhs.trim().strip_prefix(param)?.strip_prefix('.')?.trim();
    let rhs_val = resolve_var_path(rhs.trim(), vars)
        .map(|v| value_to_display(&v))
        .unwrap_or_else(|| rhs.trim().trim_matches('"').trim_matches('\'').to_owned());
    for item in items {
        if item.get(key_field).map(value_to_display).as_deref() == Some(rhs_val.as_str()) {
            return item.get(out_field).map(value_to_display);
        }
    }
    None
}

fn resolve_var_path(expr: &str, vars: &HashMap<String, Value>) -> Option<Value> {
    let expr = expr.trim();
    if let Some(v) = vars.get(expr) {
        return Some(v.clone());
    }
    // `var[index]`
    if let Some(open) = expr.find('[') {
        if expr.ends_with(']') {
            let base = expr[..open].trim();
            let idx_str = expr[open + 1..expr.len() - 1].trim();
            let idx: usize = idx_str.parse().ok()?;
            return vars.get(base)?.as_array()?.get(idx).cloned();
        }
    }
    // `var.prop`
    if let Some((base, prop)) = expr.split_once('.') {
        if prop.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return vars.get(base.trim())?.get(prop).cloned();
        }
    }
    None
}

pub(super) fn value_to_display(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                format_number(f)
            } else {
                n.to_string()
            }
        }
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn format_number(num: f64) -> String {
    if num.is_finite() && num.fract() == 0.0 && num.abs() < 1e15 {
        format!("{}", num as i64)
    } else {
        format!("{num}")
    }
}

struct ArithParser<'a> {
    input: &'a [u8],
    pos: usize,
    depth: usize,
    vars: &'a HashMap<String, Value>,
}

impl ArithParser<'_> {
    fn skip_ws(&mut self) {
        while self.pos < self.input.len() && self.input[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn parse_expr(&mut self) -> Option<f64> {
        let mut left = self.parse_term()?;
        loop {
            self.skip_ws();
            match self.input.get(self.pos) {
                Some(b'+') => {
                    self.pos += 1;
                    left += self.parse_term()?;
                }
                Some(b'-') => {
                    self.pos += 1;
                    left -= self.parse_term()?;
                }
                _ => return Some(left),
            }
        }
    }

    fn parse_term(&mut self) -> Option<f64> {
        let mut left = self.parse_factor()?;
        loop {
            self.skip_ws();
            match self.input.get(self.pos) {
                Some(b'*') => {
                    self.pos += 1;
                    left *= self.parse_factor()?;
                }
                Some(b'/') => {
                    self.pos += 1;
                    let right = self.parse_factor()?;
                    if right == 0.0 {
                        return None;
                    }
                    left /= right;
                }
                _ => return Some(left),
            }
        }
    }

    fn parse_factor(&mut self) -> Option<f64> {
        if self.depth >= MAX_ARITH_DEPTH {
            return None;
        }
        self.depth += 1;
        let result = self.parse_factor_inner();
        self.depth -= 1;
        result
    }

    fn parse_factor_inner(&mut self) -> Option<f64> {
        self.skip_ws();
        match self.input.get(self.pos)? {
            b'(' => {
                self.pos += 1;
                let value = self.parse_expr()?;
                self.skip_ws();
                if self.input.get(self.pos) != Some(&b')') {
                    return None;
                }
                self.pos += 1;
                Some(value)
            }
            b'-' => {
                self.pos += 1;
                Some(-self.parse_factor()?)
            }
            b'0'..=b'9' | b'.' => {
                let start = self.pos;
                while self.pos < self.input.len()
                    && (self.input[self.pos].is_ascii_digit() || self.input[self.pos] == b'.')
                {
                    self.pos += 1;
                }
                std::str::from_utf8(&self.input[start..self.pos])
                    .ok()?
                    .parse::<f64>()
                    .ok()
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = self.pos;
                while self.pos < self.input.len()
                    && (self.input[self.pos].is_ascii_alphanumeric()
                        || matches!(self.input[self.pos], b'_' | b'.'))
                {
                    self.pos += 1;
                }
                let ident = std::str::from_utf8(&self.input[start..self.pos]).ok()?;
                resolve_var_path(ident, self.vars)?.as_f64()
            }
            _ => None,
        }
    }
}

pub(super) fn escape_xml_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
