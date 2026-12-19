//! Instance query selectors (port of `runtime/engine/query.luau`): Instance:QueryDescendants (Studio has
//! no QueryFirstDescendant: it is not a member) with class (IsA), #Name, .Tag, [Prop = v], [$Attribute = v], the
//! combinators " ", ">>", ">", selector lists and :not(...) / :has(...).

use std::rc::Rc;

use mlua::prelude::*;
use rustc_hash::FxHashMap;
use std::cell::RefCell;

use super::{Behaviors, method, values};
use crate::{
    ClassId, Engine, InstanceId, K, NameId, State,
    dom::flags,
    instance::Member,
    lua::{Flow, instance::get, raise_plain, raw, typeof_value},
    project,
    value::Value,
};

#[derive(Debug, Default)]
struct Compound {
    /// Every class filter must hold (a space between filters does not start a new step: "Part Part" is one)
    classes: Vec<String>,
    names: Vec<String>,
    tags: Vec<String>,
    properties: Vec<(String, bool, Option<String>)>,
    not: Vec<Vec<Selector>>,
    has: Vec<Vec<Selector>>,
}

#[derive(Debug)]
struct Step {
    child_only: bool,
    compound: Compound,
}

#[derive(Debug)]
pub(super) struct Selector {
    steps: Vec<Step>,
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_name(byte: u8) -> bool {
    is_word(byte) || byte == b'-'
}

fn string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Studio's selector grammar (measured 2026-10-23 in an empty test place): whitespace is never a combinator, only `>` (a
/// child) and `>>` (a descendant) join steps, whatever surrounds them; filters separated by spaces all apply
/// to the same instance ("Model :has(> Part)", "Part #X"); a selector list answers each selector in turn
/// (tree order within it, duplicates kept); an empty query answers nothing. Malformed queries raise the
/// engine's messages.
struct Parser<'a> {
    text: &'a [u8],
    position: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.position).copied()
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.position += 1;
        }
    }

    fn run(&mut self, predicate: impl Fn(u8) -> bool) -> &[u8] {
        let start = self.position;
        while self.peek().is_some_and(&predicate) {
            self.position += 1;
        }
        &self.text[start..self.position]
    }

    /// Selectors up to the end of the text or a `)`.
    fn list(&mut self) -> Result<Vec<Selector>, String> {
        let mut selectors = vec![self.selector()?];
        self.skip_space();
        while self.peek() == Some(b',') {
            self.position += 1;
            selectors.push(self.selector()?);
            self.skip_space();
        }
        Ok(selectors)
    }

    fn selector(&mut self) -> Result<Selector, String> {
        let mut steps: Vec<Step> = Vec::new();
        let mut pending: Option<bool> = None;
        loop {
            self.skip_space();
            if self.peek() == Some(b'>') {
                if pending.is_some() {
                    return Err("Expected at least one filter".into());
                }
                if self.text[self.position..].starts_with(b">>") {
                    self.position += 2;
                    pending = Some(false);
                } else {
                    self.position += 1;
                    pending = Some(true);
                }
                continue;
            }
            if !self.peek().is_some_and(|byte| is_word(byte) || b"#.[:".contains(&byte)) {
                if pending.is_some() {
                    return Err("Expected at least one filter".into());
                }
                if steps.is_empty() {
                    return Err(if self.peek().is_none() { "Expected at least one combinator or a filter" } else { "Expected at least one filter" }.into());
                }
                return Ok(Selector { steps });
            }
            if pending.is_some() || steps.is_empty() {
                steps.push(Step { child_only: pending.take().unwrap_or(false), compound: Compound::default() });
            }
            let compound = &mut steps.last_mut().expect("a step").compound;
            self.filter(compound)?;
        }
    }

    fn filter(&mut self, compound: &mut Compound) -> Result<(), String> {
        match self.peek() {
            Some(b'#') => {
                self.position += 1;
                let name = self.run(is_name);
                if name.is_empty() {
                    return Err("Expected identifier for a name".into());
                }
                compound.names.push(string(name));
            }
            Some(b'.') => {
                self.position += 1;
                let tag = self.run(is_name);
                if tag.is_empty() {
                    return Err("Expected identifier for a tag name".into());
                }
                compound.tags.push(string(tag));
            }
            Some(b'[') => {
                self.position += 1;
                self.skip_space();
                let attribute = self.peek() == Some(b'$');
                if attribute {
                    self.position += 1;
                }
                let name = string(self.run(is_word));
                if name.is_empty() {
                    return Err("Expected identifier for a property name".into());
                }
                self.skip_space();
                let mut value = None;
                // (an attribute may stand alone: it is tested for existing)
                if !(attribute && self.peek() == Some(b']')) {
                    if self.peek() != Some(b'=') {
                        return Err("comparison operator expected after property name".into());
                    }
                    self.position += 1;
                    self.skip_space();
                    value = Some(if self.peek() == Some(b'"') {
                        self.position += 1;
                        let quoted = string(self.run(|byte| byte != b'"'));
                        if self.peek() != Some(b'"') {
                            return Err("Expected a property value".into());
                        }
                        self.position += 1;
                        quoted
                    } else {
                        let bare = string(self.run(|byte| is_name(byte) || byte == b'.'));
                        if bare.is_empty() {
                            return Err("Expected a property value".into());
                        }
                        bare
                    });
                    self.skip_space();
                }
                if self.peek() != Some(b']') {
                    return Err("Expected ']' to complete a property filter".into());
                }
                self.position += 1;
                compound.properties.push((name, attribute, value));
            }
            Some(b':') => {
                self.position += 1;
                let pseudo = string(self.run(is_name));
                if pseudo.is_empty() {
                    return Err("Expected identifier for a pseudo-class name".into());
                }
                if pseudo != "not" && pseudo != "has" {
                    return Err(format!("Pseudo-class '{pseudo}' filter is not supported"));
                }
                if self.peek() != Some(b'(') {
                    return Err(format!("Expected '(' after pseudo-class '{pseudo}'"));
                }
                self.position += 1;
                let list = self.list()?;
                if self.peek() != Some(b')') {
                    return Err("Expected ')' to complete a pseudo-class filter".into());
                }
                self.position += 1;
                if pseudo == "not" { compound.not.push(list) } else { compound.has.push(list) }
            }
            _ => {
                let class = self.run(is_word);
                compound.classes.push(string(class));
            }
        }
        Ok(())
    }
}

/// The selectors of a query; an empty (or blank) query has none.
fn parse_list(text: &[u8]) -> Result<Vec<Selector>, String> {
    if text.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(Vec::new());
    }
    let mut parser = Parser { text, position: 0 };
    let list = parser.list()?;
    match parser.peek() {
        None => Ok(list),
        Some(byte) => Err(format!("Unexpected trailing character: '{}'", byte as char)),
    }
}

struct CompiledProp {
    name: String,
    name_id: Option<NameId>,
    upper_first_id: Option<NameId>,
    attribute: bool,
    expected: Option<String>,
    expected_num: Option<f64>,
    expected_bool: Option<bool>,
}

struct CompiledCompound {
    impossible: bool,
    classes: Vec<ClassId>,
    names: Vec<Box<[u8]>>,
    tags: Vec<Box<[u8]>>,
    properties: Vec<CompiledProp>,
    not: Vec<Vec<CompiledSelector>>,
    has: Vec<Vec<CompiledSelector>>,
}

struct CompiledStep {
    child_only: bool,
    compound: CompiledCompound,
}

struct CompiledSelector {
    steps: Vec<CompiledStep>,
}

fn compile_list(lua: &Lua, engine: &Engine, list: &[Selector]) -> LuaResult<Vec<CompiledSelector>> {
    list.iter().map(|s| compile_selector(lua, engine, s)).collect()
}

fn compile_selector(lua: &Lua, engine: &Engine, selector: &Selector) -> LuaResult<CompiledSelector> {
    let steps = selector
        .steps
        .iter()
        .map(|step| -> LuaResult<CompiledStep> {
            Ok(CompiledStep {
                child_only: step.child_only,
                compound: compile_compound(lua, engine, &step.compound)?,
            })
        })
        .collect::<LuaResult<Vec<_>>>()?;
    Ok(CompiledSelector { steps })
}

fn compile_compound(lua: &Lua, engine: &Engine, compound: &Compound) -> LuaResult<CompiledCompound> {
    let mut impossible = false;
    let mut classes = Vec::with_capacity(compound.classes.len());
    for c in &compound.classes {
        match engine.reflection.class_id(c) {
            Some(cid) => classes.push(cid),
            None => impossible = true,
        }
    }
    let names = compound.names.iter().map(|n| n.as_bytes().into()).collect();
    let tags = compound.tags.iter().map(|t| t.as_bytes().into()).collect();
    let mut properties = Vec::with_capacity(compound.properties.len());
    for (name, attribute, value) in &compound.properties {
        let name_id = if *attribute { None } else { engine.reflection.name_id(name) };
        let upper_first_id = if *attribute { None } else { engine.reflection.upper_first_id(name.as_bytes()) };
        let expected_num = match value {
            Some(v) => lua.coerce_number(LuaValue::String(lua.create_string(v)?))?,
            None => None,
        };
        let expected_bool = match value.as_deref() {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => None,
        };
        properties.push(CompiledProp {
            name: name.clone(),
            name_id,
            upper_first_id,
            attribute: *attribute,
            expected: value.clone(),
            expected_num,
            expected_bool,
        });
    }
    let not = compound.not.iter().map(|l| compile_list(lua, engine, l)).collect::<LuaResult<Vec<_>>>()?;
    let has = compound.has.iter().map(|l| compile_list(lua, engine, l)).collect::<LuaResult<Vec<_>>>()?;
    Ok(CompiledCompound { impossible, classes, names, tags, properties, not, has })
}

struct Matcher<'a> {
    lua: &'a Lua,
    engine: &'a Rc<Engine>,
}

impl Matcher<'_> {
    /// `property` names the property being compared (an attribute has none): Studio compares strings,
    /// numbers, booleans (by their lower-case names) and enums, and raises for any other type.
    fn value_matches(&self, actual: &LuaValue, expected: Option<&str>, property: Option<&str>, expected_num: Option<f64>) -> LuaResult<bool> {
        let Some(expected) = expected else {
            return Ok(!matches!(actual, LuaValue::Nil | LuaValue::Boolean(false)));
        };
        Ok(match actual {
            LuaValue::Number(n) => {
                let target = match expected_num {
                    Some(v) => Some(v),
                    None => self.lua.coerce_number(LuaValue::String(self.lua.create_string(expected)?))?,
                };
                target == Some(*n)
            }
            LuaValue::Integer(n) => {
                let target = match expected_num {
                    Some(v) => Some(v),
                    None => self.lua.coerce_number(LuaValue::String(self.lua.create_string(expected)?))?,
                };
                target == Some(*n as f64)
            }
            LuaValue::Boolean(b) => (if *b { "true" } else { "false" }) == expected,
            LuaValue::String(s) => s.as_bytes() == expected.as_bytes(),
            other => {
                if typeof_value(self.engine, other) == "EnumItem" {
                    let LuaValue::UserData(ud) = other else { return Ok(false) };
                    let item = ud.borrow::<crate::lua::types::LEnumItem>()?.0;
                    let info = self.engine.reflection.enum_item_info(item);
                    return Ok(&*info.name == expected || self.engine.reflection.enum_item_path(item) == expected);
                }
                if let Some(property) = property {
                    if !matches!(other, LuaValue::Nil) {
                        return Err(LuaError::runtime(format!("Property {property} of type {} is not supported for comparison", typeof_value(self.engine, other))));
                    }
                    return Ok(false);
                }
                let tostring: LuaFunction = self.lua.globals().get("tostring")?;
                tostring.call::<String>(other.clone())? == expected
            }
        })
    }

    /// Pure-Rust evaluation of a compiled property/attribute filter while `&State` is already borrowed.
    /// Returns `None` if Lua fallback is required (custom getters, exotic datatypes, error paths).
    #[inline]
    fn prop_matches_pure(&self, state: &State, id: InstanceId, inst_class: ClassId, prop: &CompiledProp) -> Option<bool> {
        let reflection = &self.engine.reflection;
        let expected = prop.expected.as_deref();
        if prop.attribute {
            let inst = state.dom.at(id);
            let stored = if inst.has_cold() { inst.attribute(prop.name.as_bytes()) } else { None };
            return match (stored, expected) {
                (None | Some(Value::Nil), None) => Some(false),
                (Some(Value::Bool(b)), None) => Some(*b),
                (Some(_), None) => Some(true),
                // (tostring(nil) == "nil" for attributes!)
                (None | Some(Value::Nil), Some(exp)) => Some(exp == "nil"),
                (Some(Value::Bool(b)), Some(_)) => Some(prop.expected_bool == Some(*b)),
                (Some(Value::Number(n)), Some(_)) => Some(prop.expected_num == Some(*n)),
                (Some(Value::String(s)), Some(exp)) => Some(s.as_bytes() == exp.as_bytes()),
                (Some(Value::EnumItem(item)), Some(exp)) => {
                    let info = reflection.enum_item_info(*item);
                    Some(&*info.name == exp || reflection.enum_item_path(*item) == exp)
                }
                (Some(_), Some(_)) => None,
            };
        }
        let member = prop.name_id.map_or(Member::None, |name_id| self.engine.resolve_member(inst_class, name_id));
        match member {
            Member::Property { getter: false, .. } => {
                let name_id = prop.name_id.expect("property name id");
                let resolved = self.engine.member_name(inst_class, name_id);
                let val = state.dom.raw_get(id, resolved);
                match (val, expected) {
                    (None | Some(Value::Nil), _) => Some(false),
                    (Some(Value::Bool(b)), None) => Some(*b),
                    (Some(Value::Bool(b)), Some(_)) => Some(prop.expected_bool == Some(*b)),
                    (Some(Value::Number(_)), None) => Some(true),
                    (Some(Value::Number(n)), Some(_)) => Some(prop.expected_num == Some(*n)),
                    (Some(Value::String(_)), None) => Some(true),
                    (Some(Value::String(s)), Some(exp)) => Some(s.as_bytes() == exp.as_bytes()),
                    (Some(Value::EnumItem(_)), None) => Some(true),
                    (Some(Value::EnumItem(item)), Some(exp)) => {
                        let info = reflection.enum_item_info(*item);
                        Some(&*info.name == exp || reflection.enum_item_path(*item) == exp)
                    }
                    // Exotic datatype or Instance property: let Lua path raise exact error
                    (Some(_), _) => None,
                }
            }
            Member::Property { getter: true, .. } if prop.name_id == Some(K::Name as NameId) => {
                let inst = state.dom.at(id);
                match expected {
                    None => Some(true),
                    Some(exp) => match inst.stored(K::Name as NameId) {
                        Some(Value::String(s)) => Some(s.as_bytes() == exp.as_bytes()),
                        Some(_) => Some(exp.is_empty()),
                        None => Some(inst.name.as_bytes() == exp.as_bytes()),
                    },
                }
            }
            Member::Property { getter: true, .. } if prop.name_id == Some(K::ClassName as NameId) => match expected {
                None => Some(true),
                Some(exp) => Some(&*reflection.class(inst_class).name == exp),
            },
            Member::None => {
                // If not a member, not a lowercase alias, not DataModel, and no child has this name,
                // `get()` is guaranteed to fail with not-a-member, which QueryDescendants treats as non-match.
                #[cfg(feature = "bundles")]
                let has_aliases = state.project.model_assets.has_aliases();
                #[cfg(not(feature = "bundles"))]
                let has_aliases = false;
                if prop.upper_first_id.is_none()
                    && !has_aliases
                    && !state.project.client_mount_pending
                    && Some(inst_class) != reflection.k(crate::reflection::KClass::DataModel)
                    && !crate::lua::instance::needs_materialize(state, id)
                    && state.dom.find_child(id, prop.name.as_bytes()).is_none()
                {
                    return Some(false);
                }
                None
            }
            _ => None,
        }
    }

    #[inline]
    fn compound_matches_pure(&self, state: &State, id: InstanceId, compound: &CompiledCompound) -> Option<bool> {
        if compound.impossible {
            return Some(false);
        }
        let instance = state.dom.at(id);
        if instance.has(flags::BUNDLE_ROOT) {
            return None;
        }
        let class = instance.class;
        if !compound.classes.is_empty() {
            let class_info = self.engine.reflection.class(class);
            for &cid in &compound.classes {
                if !class_info.is_a(cid) {
                    return Some(false);
                }
            }
        }
        for name in &compound.names {
            if instance.name.as_bytes() != &**name {
                return Some(false);
            }
        }
        if !compound.tags.is_empty() {
            if !instance.has_cold() {
                return Some(false);
            }
            let held = &instance.cold().tags;
            for tag in &compound.tags {
                if !held.iter().any(|x| x.as_bytes() == &**tag) {
                    return Some(false);
                }
            }
        }
        for prop in &compound.properties {
            if !self.prop_matches_pure(state, id, class, prop)? {
                return Some(false);
            }
        }
        for list in &compound.not {
            if self.matches_list_pure(state, id, list, None)? {
                return Some(false);
            }
        }
        for list in &compound.has {
            if !self.has_match_pure(state, id, list)? {
                return Some(false);
            }
        }
        Some(true)
    }

    fn match_from_pure(&self, state: &State, node: InstanceId, steps: &[CompiledStep], index: usize, scope: Option<InstanceId>) -> Option<bool> {
        let step = &steps[index];
        if !self.compound_matches_pure(state, node, &step.compound)? {
            return Some(false);
        }
        let parent = state.dom.at(node).parent;
        if index == 0 {
            let Some(scope) = scope else { return Some(true) };
            if step.child_only {
                return Some(parent == Some(scope));
            }
            let mut current = parent;
            while let Some(c) = current {
                if c == scope {
                    return Some(true);
                }
                current = state.dom.at(c).parent;
            }
            return Some(false);
        }
        if step.child_only {
            return match parent {
                Some(p) if Some(p) != scope => self.match_from_pure(state, p, steps, index - 1, scope),
                _ => Some(false),
            };
        }
        let mut current = parent;
        while let Some(c) = current {
            if Some(c) == scope {
                break;
            }
            if self.match_from_pure(state, c, steps, index - 1, scope)? {
                return Some(true);
            }
            current = state.dom.at(c).parent;
        }
        Some(false)
    }

    fn matches_list_pure(&self, state: &State, id: InstanceId, list: &[CompiledSelector], scope: Option<InstanceId>) -> Option<bool> {
        for selector in list {
            if !selector.steps.is_empty() && self.match_from_pure(state, id, &selector.steps, selector.steps.len() - 1, scope)? {
                return Some(true);
            }
        }
        Some(false)
    }

    fn has_match_pure(&self, state: &State, id: InstanceId, list: &[CompiledSelector]) -> Option<bool> {
        let mut stack: Vec<InstanceId> = state.dom.at(id).children.iter().rev().copied().collect();
        while let Some(child) = stack.pop() {
            if self.matches_list_pure(state, child, list, Some(id))? {
                return Some(true);
            }
            let children = &state.dom.at(child).children;
            if !children.is_empty() {
                stack.extend(children.iter().rev().copied());
            }
        }
        Some(false)
    }

    fn compound_matches_compiled(&self, id: InstanceId, compound: &CompiledCompound) -> LuaResult<bool> {
        if let Some(matched) = self.compound_matches_pure(&self.engine.state.borrow(), id, compound) {
            return Ok(matched);
        }
        if compound.impossible {
            return Ok(false);
        }
        let (class_ok, name_ok, tags_ok) = {
            let state = self.engine.state.borrow();
            let instance = state.dom.at(id);
            let class_info = self.engine.reflection.class(instance.class);
            let class_ok = compound.classes.iter().all(|&cid| class_info.is_a(cid));
            let name_ok = compound.names.iter().all(|n| instance.name.as_bytes() == &**n);
            let tags_ok = compound.tags.is_empty()
                || (instance.has_cold() && compound.tags.iter().all(|t| instance.cold().tags.iter().any(|x| x.as_bytes() == &**t)));
            (class_ok, name_ok, tags_ok)
        };
        if !class_ok || !name_ok || !tags_ok {
            return Ok(false);
        }
        for prop in &compound.properties {
            let pure = {
                let state = self.engine.state.borrow();
                let inst = state.dom.at(id);
                if !inst.has(flags::BUNDLE_ROOT) { self.prop_matches_pure(&state, id, inst.class, prop) } else { None }
            };
            if let Some(matched) = pure {
                if !matched {
                    return Ok(false);
                }
                continue;
            }
            let actual = if prop.attribute {
                let stored = self.engine.state.borrow().dom.at(id).attribute(prop.name.as_bytes()).cloned();
                match stored {
                    Some(value) => crate::lua::convert::to_lua(self.lua, self.engine, &value)?,
                    None => LuaValue::Nil,
                }
            } else {
                match get(self.lua, self.engine, id, &LuaValue::String(self.lua.create_string(&prop.name)?)) {
                    Ok(value) => value,
                    Err(_) => return Ok(false),
                }
            };
            if !self.value_matches(&actual, prop.expected.as_deref(), (!prop.attribute).then_some(prop.name.as_str()), prop.expected_num)? {
                return Ok(false);
            }
        }
        for list in &compound.not {
            if self.matches_list_compiled(id, list, None)? {
                return Ok(false);
            }
        }
        for list in &compound.has {
            if !self.has_match_compiled(id, list)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn match_from_compiled(&self, node: InstanceId, steps: &[CompiledStep], index: usize, scope: Option<InstanceId>) -> LuaResult<bool> {
        let step = &steps[index];
        if !self.compound_matches_compiled(node, &step.compound)? {
            return Ok(false);
        }
        let parent = self.parent(node);
        if index == 0 {
            let Some(scope) = scope else { return Ok(true) };
            if step.child_only {
                return Ok(parent == Some(scope));
            }
            let mut current = parent;
            while let Some(c) = current {
                if c == scope {
                    return Ok(true);
                }
                current = self.parent(c);
            }
            return Ok(false);
        }
        if step.child_only {
            return match parent {
                Some(p) if Some(p) != scope => self.match_from_compiled(p, steps, index - 1, scope),
                _ => Ok(false),
            };
        }
        let mut current = parent;
        while let Some(c) = current {
            if Some(c) == scope {
                break;
            }
            if self.match_from_compiled(c, steps, index - 1, scope)? {
                return Ok(true);
            }
            current = self.parent(c);
        }
        Ok(false)
    }

    fn matches_list_compiled(&self, id: InstanceId, list: &[CompiledSelector], scope: Option<InstanceId>) -> LuaResult<bool> {
        for selector in list {
            if !selector.steps.is_empty() && self.match_from_compiled(id, &selector.steps, selector.steps.len() - 1, scope)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn has_match_compiled(&self, id: InstanceId, list: &[CompiledSelector]) -> LuaResult<bool> {
        let mut found = false;
        self.walk(id, |child| {
            found = self.matches_list_compiled(child, list, Some(id))?;
            Ok(!found)
        })?;
        Ok(found)
    }

    /// Walks `node`'s descendants for `selector` while holding ONE `engine.state.borrow()` on the
    /// pure-Rust fast path (dropping and re-borrowing only on nodes that require Lua evaluation).
    /// Returns how many descendants were visited.
    fn collect_compiled(&self, node: InstanceId, selector: &CompiledSelector, scope: InstanceId, result: &mut Vec<InstanceId>) -> LuaResult<usize> {
        if selector.steps.is_empty() {
            return Ok(self.engine.state.borrow().dom.descendant_count(node));
        }
        let last = selector.steps.len() - 1;
        let mut stack: Vec<InstanceId>;
        let mut state_guard = self.engine.state.borrow();
        let direct = &state_guard.dom.at(node).children;
        if direct.is_empty() {
            return Ok(0);
        }
        stack = Vec::with_capacity(direct.len().max(16));
        stack.extend(direct.iter().rev().copied());
        let mut visited = 0usize;
        while let Some(child) = stack.pop() {
            visited += 1;
            let matched = match self.match_from_pure(&state_guard, child, &selector.steps, last, Some(scope)) {
                Some(m) => m,
                None => {
                    drop(state_guard);
                    let m = self.match_from_compiled(child, &selector.steps, last, Some(scope))?;
                    state_guard = self.engine.state.borrow();
                    m
                }
            };
            if matched {
                result.push(child);
            }
            let children = &state_guard.dom.at(child).children;
            if !children.is_empty() {
                stack.extend(children.iter().rev().copied());
            }
        }
        Ok(visited)
    }

    fn compound_matches(&self, id: InstanceId, compound: &Compound) -> LuaResult<bool> {
        let (class, name_ok, tags_ok) = {
            let state = self.engine.state.borrow();
            let instance = state.dom.at(id);
            let class_ok = compound.classes.iter().all(|c| self.engine.reflection.is_a(instance.class, c));
            let name_ok = compound.names.iter().all(|n| instance.name.as_bytes() == n.as_bytes());
            let tags_ok = compound.tags.is_empty()
                || (instance.has_cold() && compound.tags.iter().all(|t| instance.cold().tags.iter().any(|x| x.as_bytes() == t.as_bytes())));
            (class_ok, name_ok, tags_ok)
        };
        if !class || !name_ok || !tags_ok {
            return Ok(false);
        }
        for (name, attribute, value) in &compound.properties {
            let actual = if *attribute {
                let stored = self.engine.state.borrow().dom.at(id).attribute(name.as_bytes()).cloned();
                match stored {
                    Some(value) => crate::lua::convert::to_lua(self.lua, self.engine, &value)?,
                    None => LuaValue::Nil,
                }
            } else {
                match get(self.lua, self.engine, id, &LuaValue::String(self.lua.create_string(name)?)) {
                    Ok(value) => value,
                    Err(_) => return Ok(false),
                }
            };
            if !self.value_matches(&actual, value.as_deref(), (!*attribute).then_some(name.as_str()), None)? {
                return Ok(false);
            }
        }
        for list in &compound.not {
            if self.matches_list(id, list, None)? {
                return Ok(false);
            }
        }
        for list in &compound.has {
            if !self.has_match(id, list)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn parent(&self, id: InstanceId) -> Option<InstanceId> {
        self.engine.state.borrow().dom.at(id).parent
    }

    fn match_from(&self, node: InstanceId, steps: &[Step], index: usize, scope: Option<InstanceId>) -> LuaResult<bool> {
        let step = &steps[index];
        if !self.compound_matches(node, &step.compound)? {
            return Ok(false);
        }
        let parent = self.parent(node);
        if index == 0 {
            let Some(scope) = scope else { return Ok(true) };
            if step.child_only {
                return Ok(parent == Some(scope));
            }
            let mut current = parent;
            while let Some(c) = current {
                if c == scope {
                    return Ok(true);
                }
                current = self.parent(c);
            }
            return Ok(false);
        }
        if step.child_only {
            return match parent {
                Some(p) if Some(p) != scope => self.match_from(p, steps, index - 1, scope),
                _ => Ok(false),
            };
        }
        let mut current = parent;
        while let Some(c) = current {
            if Some(c) == scope {
                break;
            }
            if self.match_from(c, steps, index - 1, scope)? {
                return Ok(true);
            }
            current = self.parent(c);
        }
        Ok(false)
    }

    fn matches_list(&self, id: InstanceId, list: &[Selector], scope: Option<InstanceId>) -> LuaResult<bool> {
        for selector in list {
            if !selector.steps.is_empty() && self.match_from(id, &selector.steps, selector.steps.len() - 1, scope)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a descendant of `id` matches `list` within it (in tree order, the first match ending the walk)
    fn has_match(&self, id: InstanceId, list: &[Selector]) -> LuaResult<bool> {
        let mut found = false;
        self.walk(id, |child| {
            found = self.matches_list(child, list, Some(id))?;
            Ok(!found)
        })?;
        Ok(found)
    }

    /// Calls `visit` on each descendant of `node` in tree order (GetDescendants'), until it returns false or fails. A stack in
    /// place of recursion: a script can build a chain deeper than any thread's stack holds frames for.
    fn walk(&self, node: InstanceId, mut visit: impl FnMut(InstanceId) -> LuaResult<bool>) -> LuaResult<()> {
        let mut stack: Vec<InstanceId> = self.engine.state.borrow().dom.at(node).children.iter().rev().copied().collect();
        while let Some(child) = stack.pop() {
            if !visit(child)? {
                break;
            }
            stack.extend(self.engine.state.borrow().dom.at(child).children.iter().rev());
        }
        Ok(())
    }
}

/// A collection's query (services/collections.rs): its selectors, an empty one refused as any other malformed query is
/// ("Expected at least one combinator or a filter", where QueryDescendants answers nothing).
pub(super) fn parse_collection(text: &[u8]) -> Result<Vec<Selector>, String> {
    let mut parser = Parser { text, position: 0 };
    let list = parser.list()?;
    parser.skip_space();
    match parser.peek() {
        None => Ok(list),
        Some(byte) => Err(format!("Unexpected trailing character: '{}'", byte as char)),
    }
}

/// Whether `id` may be one of what `list` matches, by what the instance holds alone (the last step's classes, names and tags; its
/// property, attribute, :not() and :has() tests and the steps above it taken as passing)
pub(super) fn may_match(state: &crate::State, reflection: &crate::reflection::Reflection, id: InstanceId, list: &[Selector]) -> bool {
    let instance = state.dom.at(id);
    list.iter().any(|selector| {
        selector.steps.last().is_some_and(|step| {
            let compound = &step.compound;
            compound.classes.iter().all(|class| reflection.is_a(instance.class, class))
                && compound.names.iter().all(|name| instance.name.as_bytes() == name.as_bytes())
                && compound.tags.iter().all(|tag| instance.cold().tags.iter().any(|held| held.as_bytes() == tag.as_bytes()))
        })
    })
}

/// Whether `id` is one of the instances `scope:QueryDescendants` of `list` answers.
pub(super) fn matches(lua: &Lua, engine: &Rc<Engine>, id: InstanceId, list: &[Selector], scope: InstanceId) -> LuaResult<bool> {
    Matcher { lua, engine }.matches_list(id, list, Some(scope))
}

/// What `scope:QueryDescendants` of `list` answers, each instance once (in the order it first comes), raising as it raises.
pub(super) fn collect_once(lua: &Lua, engine: &Rc<Engine>, scope: InstanceId, list: &[Selector]) -> Result<Vec<InstanceId>, Flow> {
    if crate::lua::instance::needs_materialize_deep(&engine.state.borrow(), scope) {
        project::materialize_deep(engine, scope);
    }
    let compiled = compile_list(lua, engine, list)?;
    let matcher = Matcher { lua, engine };
    let mut result = Vec::new();
    for selector in &compiled {
        match matcher.collect_compiled(scope, selector, scope, &mut result) {
            Ok(_) => {}
            Err(LuaError::RuntimeError(message)) if message.starts_with("Property ") => return raise_plain(message),
            Err(error) => return Err(error.into()),
        }
    }
    if list.len() > 1 {
        let mut seen = rustc_hash::FxHashSet::default();
        result.retain(|id| seen.insert(*id));
    }
    Ok(result)
}

/// The names `list` compares: whether it has a name filter (#Name), the properties ([Prop]) and the attributes ([$Attribute]) it
/// reads, in its compounds and their :not() / :has() lists.
pub(super) fn compared(list: &[Selector]) -> (bool, Vec<String>, Vec<String>) {
    fn walk(list: &[Selector], names: &mut bool, properties: &mut Vec<String>, attributes: &mut Vec<String>) {
        for selector in list {
            for step in &selector.steps {
                let compound = &step.compound;
                *names |= !compound.names.is_empty();
                for (name, attribute, _) in &compound.properties {
                    let into = if *attribute { &mut *attributes } else { &mut *properties };
                    if !into.contains(name) {
                        into.push(name.clone());
                    }
                }
                for inner in compound.not.iter().chain(&compound.has) {
                    walk(inner, names, properties, attributes);
                }
            }
        }
    }
    let (mut names, mut properties, mut attributes) = (false, Vec::new(), Vec::new());
    walk(list, &mut names, &mut properties, &mut attributes);
    (names, properties, attributes)
}

pub fn install(engine: &Rc<Engine>, behaviors: &mut Behaviors) {
    let reflection = engine.reflection.clone();
    let Some(base) = reflection.class_id("Instance") else { return };
    let cache: Rc<RefCell<FxHashMap<Vec<u8>, Rc<Vec<CompiledSelector>>>>> = Rc::default();
    let query = {
        let cache = cache.clone();
        move |lua: &Lua, engine: &Rc<Engine>, id: InstanceId, text: &[u8]| -> Result<(Vec<InstanceId>, usize), Flow> {
            if crate::lua::instance::needs_materialize_deep(&engine.state.borrow(), id) {
                project::materialize_deep(engine, id);
            }
            let cached = cache.borrow().get(text).cloned();
            let list = match cached {
                Some(list) => list,
                None => {
                    let parsed = match parse_list(text) {
                        Ok(list) => list,
                        Err(message) => return raise_plain(message),
                    };
                    let compiled = Rc::new(compile_list(lua, engine, &parsed)?);
                    cache.borrow_mut().insert(text.to_vec(), compiled.clone());
                    compiled
                }
            };
            let matcher = Matcher { lua, engine };
            // (each selector of a list answers in turn, in tree order, and an instance two of them match is listed twice)
            let mut result = Vec::new();
            let mut descendants = None;
            for selector in list.iter() {
                match matcher.collect_compiled(id, selector, id, &mut result) {
                    Ok(visited) => {
                        if descendants.is_none() {
                            descendants = Some(visited);
                        }
                    }
                    // (a comparison Studio does not support raises its own text, with no position)
                    Err(LuaError::RuntimeError(message)) if message.starts_with("Property ") => return raise_plain(message),
                    Err(error) => return Err(error.into()),
                }
            }
            let count = match descendants {
                Some(n) => n,
                None => engine.state.borrow().dom.descendant_count(id),
            };
            Ok((result, count))
        }
    };
    let query = Rc::new(query);
    if let Some(name) = reflection.name_id("QueryDescendants") {
        let query = query.clone();
        behaviors.add_method(base, name, method(move |lua, engine, id, args| {
            let text = selector(lua, engine, args)?;
            // (the call's own touch of the root says whether it was cold)
            let cold = engine.state.borrow().sched.touched.borrow_mut().take_last_cold();
            let (found, descendant_count) = query(lua, engine, id, &text)?;
            // (Studio: about 10 ns a descendant looked at and 15 a match, cost.rs; the frame's first query runs its code cold, and a
            // node the frame had not touched is read cold: Path::Query, QUERY_COLD_NODE)
            let table = {
                let state = engine.state.borrow();
                let mut seconds = descendant_count as f64 * crate::cost::QUERIED + found.len() as f64 * crate::cost::QUERY_FOUND;
                let mut touched = state.sched.touched.borrow_mut();
                touched.count(|ops| ops.queries += 1);
                seconds += touched.first_path(crate::cost::Path::Query)
                    + if cold { touched.cold(crate::cost::QUERY_COLD, crate::cost::ColdKey::Instance(id.index, state.dom.at(id).class)) } else { 0.0 };
                drop(touched);
                state.sched.charge(seconds);
                crate::boundary::add_cost(seconds);
                raw::create_instance_table_with_state(lua, engine, &state, &found)?
            };
            Ok(values([LuaValue::Table(table)]))
        }));
    }
}

/// QueryDescendants' selector as Luau's own argument check reads it (measured, 0.747, a playing client and a server:
/// tools/parity/probes/service_answers.luau): a string, or a number as its text; anything else raises at the calling line,
/// "invalid argument #2 (string expected, got boolean)", and no argument at all "missing argument #2 (string expected)". Called
/// through the method read as a value, the message names it: "invalid argument #2 to 'QueryDescendants' (...)".
fn selector(lua: &Lua, engine: &Engine, args: &crate::lua::Args) -> Result<Vec<u8>, Flow> {
    let value = args.get(1);
    match value {
        LuaValue::String(text) => return Ok(text.as_bytes().to_vec()),
        LuaValue::Number(_) | LuaValue::Integer(_) => {
            if let Ok(Some(text)) = lua.coerce_string(value.clone()) {
                return Ok(text.as_bytes().to_vec());
            }
        }
        _ => {}
    }
    // (the C function the call runs in: the method's own, named so, when it was read as a value (its callback the frame below);
    // __namecall's for a `:` call)
    let frame = |level: usize| lua.inspect_stack(level, |debug| (debug.names().name.map(|name| name.into_owned()), debug.source().what == "C"));
    let named = match frame(0) {
        Some((Some(name), _)) if name == "QueryDescendants" => true,
        Some((Some(name), _)) if name == "__namecall" => false,
        _ => matches!(frame(1), Some((Some(name), true)) if name == "QueryDescendants"),
    };
    let to = if named { " to 'QueryDescendants'" } else { "" };
    if args.len() < 2 {
        return crate::lua::raise_at_caller(format!("missing argument #2{to} (string expected)"));
    }
    crate::lua::raise_at_caller(format!("invalid argument #2{to} (string expected, got {})", crate::lua::typeof_value(engine, value)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Vec<Selector> {
        parse_list(text.as_bytes()).unwrap()
    }

    fn error(text: &str) -> String {
        parse_list(text.as_bytes()).err().unwrap()
    }

    /// The grammar and the messages Studio gave (an empty test place, 2026-10-23, a handler_order probe).
    #[test]
    fn parses_selectors_as_studio_does() {
        let list = parse("Frame#Main>.Tagged[Visible = true], TextLabel:not(#Skip)");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].steps.len(), 2);
        assert_eq!(list[0].steps[0].compound.classes, ["Frame"]);
        assert_eq!(list[0].steps[0].compound.names, ["Main"]);
        assert!(list[0].steps[1].child_only);
        assert_eq!(list[0].steps[1].compound.tags, ["Tagged"]);
        assert_eq!(list[0].steps[1].compound.properties, vec![("Visible".to_string(), false, Some("true".to_string()))]);
        assert_eq!(list[1].steps[0].compound.not.len(), 1);
        // spaces never make a step: "Model > Part" is a child step, "Part Part" one step with two classes
        assert!(parse("A > B")[0].steps[1].child_only && parse("A  >  B")[0].steps[1].child_only && !parse("A >> B")[0].steps[1].child_only);
        assert_eq!(parse("Part Part")[0].steps.len(), 1);
        assert_eq!(parse("Model :has(> Part)")[0].steps[0].compound.has.len(), 1);
        assert!(parse("").is_empty() && parse("  ").is_empty());
        for (text, message) in [
            ("*", "Expected at least one filter"),
            (",Part", "Expected at least one filter"),
            ("Part,,Part", "Expected at least one filter"),
            ("Part >", "Expected at least one filter"),
            ("Part >> >> Part", "Expected at least one filter"),
            ("Part,", "Expected at least one combinator or a filter"),
            ("Part:not(", "Expected at least one combinator or a filter"),
            ("Part:not()", "Expected at least one filter"),
            ("#", "Expected identifier for a name"),
            (".", "Expected identifier for a tag name"),
            (":", "Expected identifier for a pseudo-class name"),
            ("Part:bad(1)", "Pseudo-class 'bad' filter is not supported"),
            ("Part[", "Expected identifier for a property name"),
            ("[Anchored]", "comparison operator expected after property name"),
            ("Part[Anchored ~= true]", "comparison operator expected after property name"),
            ("Part[Anchored == false]", "Expected a property value"),
            ("Part[Name='P']", "Expected a property value"),
            ("Part[Anchored = false", "Expected ']' to complete a property filter"),
            ("Part)", "Unexpected trailing character: ')'"),
        ] {
            assert_eq!(error(text), message, "{text}");
        }
    }
}
