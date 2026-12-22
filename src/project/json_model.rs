//! Rojo's JSON models (`*.model.json`, https://rojo.space/docs/v7/sync-details/#json-models): an
//! instance tree written by hand, which Rojo puts in the place as one instance named after the file
//! (a project RemoteEvent is often just `{"className": "RemoteEvent"}`).
//!
//! The format is Rojo 7's (its src/snapshot_middleware/json_model.rs and src/resolution.rs):
//! `className` (or `ClassName`); `name` / `Name`, a child's name, its class name when absent (the top
//! instance takes the file's name and its own is ignored, as since Rojo 6); `properties` /
//! `Properties`; `attributes`; `children` / `Children`. A property value is explicit, rbx-dom's form
//! of a value (`{"Vector3": [1, 2, 3]}`), or implicit, read by the property's type in rbx-dom's
//! reflection database: a string for a string, Content or enum item name, a number, a bool, `[x, y]` /
//! `[x, y, z]` for vectors and colours, twelve numbers for a CFrame, an array of strings for Tags, a
//! Font object. A property rbx-dom's database does not have (it is older than the engine's Studio
//! dump: InputBinding.Type, SurfaceAppearance.ResampleMode) is read by the engine's reflection, and
//! an enum item name by the engine's enum (KeyCode.MouseWheel), as the Rojo release that knows them
//! reads them. An attribute is explicit, a string, a number or a bool. A file holding only white
//! space makes nothing; one Rojo would reject (not a model, an unknown property given implicitly, a
//! value of the wrong type) makes nothing either and is reported.
//!
//! The tree then goes through rbx_binary and back, as `rojo build` writes it into a place: a property
//! that does not serialize is dropped (a part's Position: its CFrame holds it), a part's Color is kept
//! as Color3uint8, and the result converts as any model file does ([`super::ModelPlan`]).

use rustc_hash::FxHashMap;

use rbx_dom_weak::{
    InstanceBuilder, WeakDom,
    types::{Attributes, CFrame, Color3, Content, ContentId, Enum, Font, MaterialColors, Matrix3, Tags, Variant, VariantType, Vector2, Vector3},
};
use rbx_reflection::DataType;
use serde::Deserialize;

use crate::Reflection;

// (fields in Rojo's order and of its types: one of another type is refused alike, the first in order first)
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonModel {
    #[serde(rename = "$schema")]
    #[allow(dead_code)]
    schema: Option<String>,
    #[serde(alias = "Name")]
    name: Option<String>,
    #[serde(alias = "ClassName")]
    class_name: String,
    #[allow(dead_code)]
    id: Option<String>,
    #[serde(alias = "Children", default)]
    children: Vec<JsonModel>,
    #[serde(alias = "Properties", default)]
    properties: FxHashMap<String, UnresolvedValue>,
    #[serde(default)]
    attributes: FxHashMap<String, UnresolvedValue>,
}

/// A value as written: explicit (rbx-dom's tagged form) or one whose type the property decides. (Named as Rojo's
/// resolution.rs names it, which serde's "data did not match any variant of untagged enum UnresolvedValue" says.)
#[derive(Deserialize)]
#[serde(untagged)]
enum UnresolvedValue {
    Explicit(Variant),
    Implicit(Implicit),
}

/// The shapes an implicit value can take, tried in Rojo's order (its AmbiguousValue, whose variant names its Debug form
/// prints in "Cannot unambiguously resolve the value Array2([1.0, 2.0])").
#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum Implicit {
    Bool(bool),
    String(String),
    StringArray(Vec<String>),
    Number(f64),
    Array2([f64; 2]),
    Array3([f64; 3]),
    // (no property takes four numbers: read so that one given is reported as such, as Rojo does)
    #[allow(dead_code)]
    Array4([f64; 4]),
    Array12([f64; 12]),
    Attributes(Attributes),
    Font(Font),
    MaterialColors(MaterialColors),
}

impl Implicit {
    fn describe(&self) -> &'static str {
        match self {
            Implicit::Bool(_) => "a bool",
            Implicit::String(_) => "a string",
            Implicit::StringArray(_) => "an array of strings",
            Implicit::Number(_) => "a number",
            Implicit::Array2(_) => "an array of two numbers",
            Implicit::Array3(_) => "an array of three numbers",
            Implicit::Array4(_) => "an array of four numbers",
            Implicit::Array12(_) => "an array of twelve numbers",
            Implicit::Attributes(_) => "an object containing attributes",
            Implicit::Font(_) => "an object describing a Font",
            Implicit::MaterialColors(_) => "an object describing MaterialColors",
        }
    }

    /// The value of `class_name.property` this stands for, by the property's type (its errors in Rojo's words).
    fn resolve(self, class_name: &str, property: &str) -> Result<Variant, String> {
        match property_type(class_name, property).ok_or_else(|| format!("Unknown property {class_name}.{property}"))? {
            PropertyType::Enum(enum_name) => {
                let wrong = |what: &str| format!("Invalid value for property {class_name}.{property}. Got {what} but expected a member of the {enum_name} enum such as {}", enum_examples(&enum_name));
                match self {
                    Implicit::String(item) => enum_item_value(&enum_name, &item).map(|value| Enum::from_u32(value).into()).ok_or_else(|| wrong(&item)),
                    other => Err(wrong(other.describe())),
                }
            }
            PropertyType::Unknown => Err(format!("Unknown data type for property {class_name}.{property}")),
            PropertyType::Value(kind) => match (kind, self) {
                (VariantType::Bool, Implicit::Bool(value)) => Ok(value.into()),
                (VariantType::Float32, Implicit::Number(value)) => Ok((value as f32).into()),
                (VariantType::Float64, Implicit::Number(value)) => Ok(value.into()),
                (VariantType::Int32, Implicit::Number(value)) => Ok((value as i32).into()),
                (VariantType::Int64, Implicit::Number(value)) => Ok((value as i64).into()),
                (VariantType::String, Implicit::String(value)) => Ok(value.into()),
                (VariantType::Tags, Implicit::StringArray(value)) => Ok(Tags::from(value).into()),
                (VariantType::Content, Implicit::String(value)) => Ok(Content::from(value).into()),
                (VariantType::ContentId, Implicit::String(value)) => Ok(ContentId::from(value).into()),
                (VariantType::Vector2, Implicit::Array2(v)) => Ok(Vector2::new(v[0] as f32, v[1] as f32).into()),
                (VariantType::Vector3, Implicit::Array3(v)) => Ok(Vector3::new(v[0] as f32, v[1] as f32, v[2] as f32).into()),
                (VariantType::Color3, Implicit::Array3(v)) => Ok(Color3::new(v[0] as f32, v[1] as f32, v[2] as f32).into()),
                (VariantType::CFrame, Implicit::Array12(v)) => {
                    let v = v.map(|n| n as f32);
                    let axes = Matrix3::new(Vector3::new(v[3], v[4], v[5]), Vector3::new(v[6], v[7], v[8]), Vector3::new(v[9], v[10], v[11]));
                    Ok(CFrame::new(Vector3::new(v[0], v[1], v[2]), axes).into())
                }
                (VariantType::Attributes, Implicit::Attributes(value)) => Ok(value.into()),
                (VariantType::Font, Implicit::Font(value)) => Ok(value.into()),
                (VariantType::MaterialColors, Implicit::MaterialColors(value)) => Ok(value.into()),
                (VariantType::Ref, Implicit::String(_)) => Err(format!("Cannot resolve Ref properties as a String.Use an attribute named `Rojo_Target_{property}")),
                (kind, other) => Err(format!("Wrong type of value for property {class_name}.{property}. Expected {kind:?}, got {}", other.describe())),
            },
        }
    }
}

/// What an implicit value of a property is read as.
enum PropertyType {
    Enum(String),
    Value(VariantType),
    Unknown,
}

/// `class_name.property`'s type: rbx-dom's descriptor, as Rojo resolves it, else the engine's reflection for a property
/// rbx-dom's (older) database does not have.
fn property_type(class_name: &str, property: &str) -> Option<PropertyType> {
    if let Some(descriptor) = crate::record::encode::dom_property(class_name, property) {
        return Some(match &descriptor.data_type {
            DataType::Enum(enum_name) => PropertyType::Enum(enum_name.to_string()),
            DataType::Value(kind) => PropertyType::Value(*kind),
            _ => PropertyType::Unknown,
        });
    }
    let reflection = Reflection::shared().ok()?;
    let info = reflection.class_property(reflection.class_id(class_name)?, reflection.name_id(property)?)?;
    if let Some(enum_name) = &info.enum_name {
        return Some(PropertyType::Enum(enum_name.to_string()));
    }
    Some(match &*info.engine_type_name {
        "bool" => PropertyType::Value(VariantType::Bool),
        "float" => PropertyType::Value(VariantType::Float32),
        "double" => PropertyType::Value(VariantType::Float64),
        "int" => PropertyType::Value(VariantType::Int32),
        "int64" => PropertyType::Value(VariantType::Int64),
        "string" => PropertyType::Value(VariantType::String),
        "Content" => PropertyType::Value(VariantType::Content),
        "ContentId" => PropertyType::Value(VariantType::ContentId),
        "Vector2" => PropertyType::Value(VariantType::Vector2),
        "Vector3" => PropertyType::Value(VariantType::Vector3),
        "Color3" => PropertyType::Value(VariantType::Color3),
        "CoordinateFrame" => PropertyType::Value(VariantType::CFrame),
        "Font" => PropertyType::Value(VariantType::Font),
        _ => PropertyType::Unknown,
    })
}

/// The value of the item named `item` of `enum_name`: the engine's enum first (it has the items a newer Studio added),
/// then rbx-dom's.
fn enum_item_value(enum_name: &str, item: &str) -> Option<u32> {
    if let Ok(reflection) = Reflection::shared() {
        if let Some(id) = reflection.enum_item(enum_name, item) {
            return Some(reflection.enum_item_info(id).value as u32);
        }
    }
    let database = rbx_reflection_database::get().ok()?;
    database.enums.get(enum_name)?.items.get(item).copied()
}

/// Rojo's list of an enum's items in an error (nonexhaustive_list over rbx-dom's items in byte order): the first nine, then
/// "or <the last>" for up to eight items, "or <n> more" past that
fn enum_examples(enum_name: &str) -> String {
    let mut items: Vec<&str> = rbx_reflection_database::get().ok().and_then(|database| database.enums.get(enum_name)).map(|descriptor| descriptor.items.keys().map(|item| item.as_ref()).collect()).unwrap_or_default();
    items.sort();
    let Some(last) = items.last() else { return String::new() };
    let shown = (items.len() - 1).min(9);
    let mut text: String = items[..shown].iter().map(|item| format!("{item}, ")).collect();
    if items.len() > 8 {
        text.push_str(&format!("or {} more", items.len() - shown));
    } else {
        text.push_str(&format!("or {last}"));
    }
    text
}

impl UnresolvedValue {
    fn resolve(self, class_name: &str, property: &str) -> Result<Variant, String> {
        match self {
            UnresolvedValue::Explicit(value) => Ok(value),
            UnresolvedValue::Implicit(value) => value.resolve(class_name, property),
        }
    }

    /// An attribute's value: explicit, or a string, a number (Float64) or a bool (Rojo's resolve_unambiguous).
    fn resolve_attribute(self) -> Result<Variant, String> {
        match self {
            UnresolvedValue::Explicit(value) => Ok(value),
            UnresolvedValue::Implicit(Implicit::Bool(value)) => Ok(value.into()),
            UnresolvedValue::Implicit(Implicit::Number(value)) => Ok(value.into()),
            UnresolvedValue::Implicit(Implicit::String(value)) => Ok(value.into()),
            UnresolvedValue::Implicit(other) => Err(format!("Cannot unambiguously resolve the value {other:?}")),
        }
    }
}

/// `values` (properties of an instance of `class_name`, in name order) without those another of them writes over, as `rojo build`
/// 7.6.1 writes them: rbx-dom writes an alias as the property it stands for (`size` as `Size`) and a migrated property as its new
/// one (`Font` as `FontFace`, `BrickColor` as `Color`), and the value given under that property's own name is the one kept
/// (rbx_binary 2.0.1 panics on two values for one property)
fn one_per_written(class_name: &str, mut values: Vec<(String, Variant)>) -> Vec<(String, Variant)> {
    use rbx_reflection::{PropertyKind, PropertySerialization};
    let written_as = |property: &str| -> Option<String> {
        match &crate::record::encode::dom_property(class_name, property)?.kind {
            PropertyKind::Alias { alias_for } => Some(alias_for.to_string()),
            PropertyKind::Canonical { serialization: PropertySerialization::Migrate(migration) } => Some(migration.new_property_name.clone()),
            _ => None,
        }
    };
    if values.len() < 2 {
        return values;
    }
    let targets: Vec<Option<String>> = values.iter().map(|(property, _)| written_as(property).filter(|target| target != property)).collect();
    if targets.iter().all(Option::is_none) {
        return values;
    }
    // (the properties given under their own names first, then each other one unless an earlier one writes its property)
    let mut written: Vec<String> = values.iter().zip(&targets).filter(|(_, target)| target.is_none()).map(|((property, _), _)| property.clone()).collect();
    let mut targets = targets.into_iter();
    values.retain(|_| match targets.next().flatten() {
        None => true,
        Some(target) if written.contains(&target) => false,
        Some(target) => {
            written.push(target);
            true
        }
    });
    values
}

/// Whether an attribute value round-trips through `rbx_binary` unconditionally and identically on known classes
#[inline]
fn is_simple_attribute(value: &Variant) -> bool {
    matches!(value, Variant::Bool(_) | Variant::Float64(_) | Variant::String(_))
}

/// Whether `class_name` is in `rbx_reflection_database`, so `rbx_binary` knows to serialize `Attributes` as
/// `AttributesSerialize` (for an unknown class, `rbx_binary` rejects `Attributes` with "Unsupported property type")
#[inline]
fn class_supports_attributes(class_name: &str) -> bool {
    rbx_reflection_database::get().ok().is_some_and(|db| db.classes.contains_key(class_name))
}

/// The instance `model` describes, named `name`, and whether the whole subtree has no regular properties and only
/// simple attributes (`Bool`/`Float64`/`String`) on known classes, so `rbx_binary` round-tripping is an identity transform.
fn build(model: JsonModel, name: String) -> Result<(InstanceBuilder, bool), String> {
    let JsonModel { class_name, children, properties, attributes, .. } = model;
    let mut builder = InstanceBuilder::new(class_name.as_str()).with_name(name);
    let mut simple = properties.is_empty();
    if !properties.is_empty() {
        let mut properties: Vec<(String, UnresolvedValue)> = properties.into_iter().collect();
        crate::sort::by(&mut properties, |(a, _), (b, _)| a.cmp(b));
        let mut values = Vec::with_capacity(properties.len());
        for (property, value) in properties {
            let value = value.resolve(&class_name, &property)?;
            values.push((property, value));
        }
        for (property, value) in one_per_written(&class_name, values) {
            builder.add_property(property.as_str(), value);
        }
    }
    if !attributes.is_empty() {
        simple &= class_supports_attributes(&class_name);
        let mut attributes: Vec<(String, UnresolvedValue)> = attributes.into_iter().collect();
        crate::sort::by(&mut attributes, |(a, _), (b, _)| a.cmp(b));
        let mut list = Attributes::new();
        for (attribute, value) in attributes {
            let value = value.resolve_attribute()?;
            simple &= is_simple_attribute(&value);
            list.insert(attribute, value);
        }
        builder.add_property("Attributes", list);
    }
    for child in children {
        let child_name = child.name.clone().unwrap_or_else(|| child.class_name.clone());
        let (child_builder, child_simple) = build(child, child_name)?;
        simple &= child_simple;
        builder.add_child(child_builder);
    }
    Ok((builder, simple))
}

/// A `.model.json` file's instance tree (its top instance named `name`) as a decoded model whose root
/// holds it; None for a file of white space alone. Read as Rojo reads it (lenient JSON, data_files.rs: a byte order mark is
/// refused, as `rojo build` 7.6.1 refuses it), its errors in Rojo's words.
pub fn decode(bytes: &[u8], name: &str) -> Result<Option<WeakDom>, String> {
    decode_with_id(bytes, name).map(|res| res.map(|(dom, _)| dom))
}

/// [`decode`], also returning the top instance's `id` (for Rojo's Ref attributes) from the same parse.
pub(crate) fn decode_with_id(bytes: &[u8], name: &str) -> Result<Option<(WeakDom, Option<String>)>, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "File was not valid UTF-8".to_string())?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    let model: JsonModel = super::data_files::read_json_as(text.as_bytes()).map_err(|error| format!("File is not a valid JSON model ({error})"))?;
    let id = model.id.clone();
    let (top, simple) = build(model, name.to_string()).map_err(|error| format!("Could not load JSON model ({error})"))?;
    let dom = if simple {
        let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
        dom.insert(dom.root_ref(), top);
        dom
    } else {
        written(top)?
    };
    Ok(Some((dom, id)))
}

/// One instance tree as `rojo build` writes it into a place: through rbx_binary and back, as a decoded model whose root
/// holds it
fn written(top: InstanceBuilder) -> Result<WeakDom, String> {
    let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
    let top = dom.insert(dom.root_ref(), top);
    let mut file = Vec::new();
    rbx_binary::to_writer(&mut file, &dom, &[top]).map_err(|error| error.to_string())?;
    // (bytes written just above: never an archive, so nothing to note)
    super::decode_model(&file).map(|(dom, _)| dom)
}

/// Rojo's meta file beside a file (`x.meta.json`, its AdjacentMetadata): `className` is no field of it and, like any other
/// unknown field, is ignored. `$schema`, `id` and `ignoreUnknownInstances` change nothing a build makes.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct AdjacentMetadata {
    #[serde(rename = "$schema")]
    schema: Option<String>,
    id: Option<String>,
    ignore_unknown_instances: Option<bool>,
    #[serde(default)]
    properties: FxHashMap<String, UnresolvedValue>,
    #[serde(default)]
    attributes: FxHashMap<String, UnresolvedValue>,
}

/// A directory's `init.meta.json` (Rojo's DirectoryMetadata): the same and `className`
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct DirectoryMetadata {
    #[serde(rename = "$schema")]
    schema: Option<String>,
    id: Option<String>,
    ignore_unknown_instances: Option<bool>,
    #[serde(default)]
    properties: FxHashMap<String, UnresolvedValue>,
    #[serde(default)]
    attributes: FxHashMap<String, UnresolvedValue>,
    class_name: Option<String>,
}

/// A meta file's values, read as Rojo reads it (lenient JSON, data_files.rs)
pub(crate) struct Meta {
    pub class_name: Option<String>,
    /// Its `id`, which Rojo's Ref attributes name ([`crate::project::resolve_rojo_refs`])
    pub id: Option<String>,
    properties: Vec<(String, UnresolvedValue)>,
    attributes: Vec<(String, UnresolvedValue)>,
}

/// Why a meta file's values were not applied: Rojo refuses the build in each case
pub(crate) enum MetaError {
    /// A property that does not resolve (Rojo: "error applying meta file <path>", then this)
    Property(String),
    /// An attribute that does not (Rojo says this alone)
    Attribute(String),
    /// The instance does not write (rbx_binary's error)
    Write(String),
}

impl Meta {
    /// A meta file's bytes; `directory` for an init.meta.json. Err: why Rojo refuses it ("JSONC parse error (...)", "File
    /// contains no JSON value", "Invalid JSON structure (...)"), which Rojo prefixes with "File contained malformed
    /// .meta.json data" (or "init.meta.json") and the file.
    pub(crate) fn read(bytes: &[u8], directory: bool) -> Result<Meta, String> {
        let (class_name, id, properties, attributes) = if directory {
            let meta: DirectoryMetadata = super::data_files::read_json_as(bytes)?;
            (meta.class_name, meta.id, meta.properties, meta.attributes)
        } else {
            let meta: AdjacentMetadata = super::data_files::read_json_as(bytes)?;
            (None, meta.id, meta.properties, meta.attributes)
        };
        // (Rojo drains hash maps, in no order: in name order here, so the first error is always the same one)
        let mut properties: Vec<(String, UnresolvedValue)> = properties.into_iter().collect();
        crate::sort::by(&mut properties, |(a, _), (b, _)| a.cmp(b));
        let mut attributes: Vec<(String, UnresolvedValue)> = attributes.into_iter().collect();
        crate::sort::by(&mut attributes, |(a, _), (b, _)| a.cmp(b));
        Ok(Meta { class_name, id, properties, attributes })
    }

    /// Whether it sets no value
    pub(crate) fn is_empty(&self) -> bool {
        self.properties.is_empty() && self.attributes.is_empty()
    }

    /// Its values on an instance of class `class_name` named `name`, as `rojo build` writes them (resolved by the class's
    /// property types, then through rbx_binary): a decoded model whose root holds that one instance. Its attributes replace
    /// a property `Attributes` it also gives, as Rojo inserts them after the properties.
    pub(crate) fn model(self, class_name: &str, name: &str) -> Result<WeakDom, MetaError> {
        self.model_skipping(class_name, name, &[]).map(|(dom, _)| dom)
    }

    /// [`Meta::model`] without the properties named in `skipped`, each resolved first (so one Rojo can't resolve is refused
    /// alike); with the names it gave of those
    fn model_skipping(self, class_name: &str, name: &str, skipped: &[&str]) -> Result<(WeakDom, Vec<String>), MetaError> {
        let mut builder = InstanceBuilder::new(class_name).with_name(name);
        let mut left_out = Vec::new();
        let mut values = Vec::with_capacity(self.properties.len());
        for (property, value) in self.properties {
            let value = value.resolve(class_name, &property).map_err(MetaError::Property)?;
            if skipped.contains(&property.as_str()) {
                left_out.push(property);
                continue;
            }
            values.push((property, value));
        }
        let mut simple = values.is_empty();
        for (property, value) in one_per_written(class_name, values) {
            builder.add_property(property.as_str(), value);
        }
        if !self.attributes.is_empty() {
            simple &= class_supports_attributes(class_name);
            let mut list = Attributes::new();
            for (attribute, value) in self.attributes {
                let value = value.resolve_attribute().map_err(MetaError::Attribute)?;
                simple &= is_simple_attribute(&value);
                list.insert(attribute, value);
            }
            builder.add_property("Attributes", list);
        }
        if simple {
            let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
            dom.insert(dom.root_ref(), builder);
            return Ok((dom, left_out));
        }
        written(builder).map(|dom| (dom, left_out)).map_err(MetaError::Write)
    }
}

/// What rbx_binary says writing a Ref into property `property` of an instance of class `class_name` named `name`, which is no Ref
/// property ("Property type mismatch: Expected StringValue.Value to be of type String, ..."): Rojo refuses such a build. None
/// when it writes (a property rbx-dom doesn't know)
pub(crate) fn ref_refused(class_name: &str, name: &str, property: &str) -> Option<String> {
    let builder = InstanceBuilder::new(class_name).with_name(name).with_property(property, rbx_dom_weak::types::Ref::new());
    written(builder).err()
}

/// A Rojo project node's `$properties` and `$attributes` (its ProjectNode's), as the project file `file` gives them. Checked
/// when the project is read ([`NodeValues::new`], [`check_tree`]), resolved where the node's instance is made, by its class
/// ([`NodeValues::model`]).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NodeValues {
    /// The project file, as messages name it
    pub file: String,
    properties: Vec<(String, serde_json::Value)>,
    attributes: Vec<(String, serde_json::Value)>,
}

impl NodeValues {
    /// The values of node `node` (its path in the tree, for messages) of project file `file`; None when it gives none. Err: why
    /// Rojo refuses the project (7.6.1: "Error parsing Rojo project", "Failed to deserialize JSON"): either is not an object,
    /// or a value has none of the forms a value takes (null, `[[0, 1], [0, 2]]`, an attribute `{"x": 1}`).
    pub(crate) fn new(properties: Option<&serde_json::Value>, attributes: Option<&serde_json::Value>, node: &str, file: &str) -> Result<Option<NodeValues>, String> {
        let read = |field: &str, value: Option<&serde_json::Value>| -> Result<Vec<(String, serde_json::Value)>, String> {
            let Some(value) = value else { return Ok(Vec::new()) };
            let serde_json::Value::Object(entries) = value else {
                return Err(format!("Failed to deserialize JSON: {node}'s {field} is not an object"));
            };
            let mut entries: Vec<(String, serde_json::Value)> = entries.iter().map(|(key, value)| (key.clone(), value.clone())).collect();
            for (key, value) in &entries {
                if let Err(error) = UnresolvedValue::deserialize(value) {
                    return Err(format!("Failed to deserialize JSON: {node}'s {field}: {key}: {error}"));
                }
            }
            // (Rojo keeps them in hash maps, which it drains in no order: in name order here, so the first error is always the same one)
            crate::sort::by(&mut entries, |(a, _), (b, _)| a.cmp(b));
            Ok(entries)
        };
        let properties = read("$properties", properties)?;
        let attributes = read("$attributes", attributes)?;
        Ok((!properties.is_empty() || !attributes.is_empty()).then(|| NodeValues { file: file.to_string(), properties, attributes }))
    }

    /// Its values on an instance of class `class_name` named `name`, as `rojo build` 7.6.1 writes them (snapshot_project_node):
    /// as a meta file's ([`Meta::model`]), with `Name` and `Parent` resolved and then left out, which Rojo warns about. The
    /// names of those it gave.
    pub(crate) fn model(&self, class_name: &str, name: &str) -> Result<(WeakDom, Vec<String>), MetaError> {
        // (each value deserialized when the project was read)
        let read = |entries: &[(String, serde_json::Value)]| entries.iter().filter_map(|(key, value)| Some((key.clone(), UnresolvedValue::deserialize(value).ok()?))).collect();
        let meta = Meta { class_name: None, id: None, properties: read(&self.properties), attributes: read(&self.attributes) };
        meta.model_skipping(class_name, name, &["Name", "Parent"])
    }
}

/// Whether every node of project tree `tree` (`file`'s) gives `$properties` and `$attributes` Rojo reads ([`NodeValues::new`]);
/// Err: why Rojo refuses the project
pub(crate) fn check_tree(tree: &serde_json::Value, file: &str) -> Result<(), String> {
    fn check(node: &serde_json::Map<String, serde_json::Value>, path: &mut String, file: &str) -> Result<(), String> {
        NodeValues::new(node.get("$properties"), node.get("$attributes"), path, file)?;
        for (name, child) in node {
            if let (false, Some(child)) = (name.starts_with('$'), child.as_object()) {
                let length = path.len();
                path.push('.');
                path.push_str(name);
                check(child, path, file)?;
                path.truncate(length);
            }
        }
        Ok(())
    }
    match tree.as_object() {
        Some(tree) => check(tree, &mut String::from("tree"), file),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::ModelPlan;

    /// Simple models and meta files (no regular properties, only Bool/Float64/String attributes) bypass the `rbx_binary`
    /// roundtrip while producing the exact same `ModelPlan` as `written()`. Non-simple models/metas (regular properties,
    /// explicit Variant attributes, invalid values) still go through `written()`.
    #[test]
    fn simple_model_and_meta_bypass_matches_rbx_binary_roundtrip() {
        let reflection = Reflection::shared().unwrap();
        let cases = [
            r#"{"className":"RemoteEvent"}"#,
            r#"{"className":"RemoteEvent","id":"rem-1","attributes":{"Count":42,"Enabled":true,"Label":"hello","Neg":-0.5}}"#,
            r#"{"className":"Folder","children":[{"name":"Inner","className":"BindableEvent","attributes":{"Flag":false,"Text":"a\nb"}}]}"#,
            r#"{"className":"Part","attributes":{"Tag":"simple"}}"#,
            r#"{"className":"UnknownCustomClass"}"#,
        ];
        for json in cases {
            let (dom_fast, id) = decode_with_id(json.as_bytes(), "Top").unwrap().unwrap();
            let model: JsonModel = super::super::data_files::read_json_as(json.as_bytes()).unwrap();
            assert_eq!(id, model.id);
            let (builder, simple) = build(model, "Top".to_string()).unwrap();
            assert!(simple, "expected simple fast path for {json}");
            let dom_ref = written(builder).unwrap();
            let plan_fast = ModelPlan::new(&reflection, &dom_fast, dom_fast.root().children());
            let plan_ref = ModelPlan::new(&reflection, &dom_ref, dom_ref.root().children());
            assert_eq!(format!("{plan_fast:?}"), format!("{plan_ref:?}"), "ModelPlan mismatch for {json}");
        }
        // Unknown class with attributes must NOT bypass rbx_binary, preserving its exact error
        let unknown_attrs = br#"{"className":"UnknownCustomClass","attributes":{"X":1,"Y":"ok"}}"#;
        let err = decode_with_id(unknown_attrs, "Top").unwrap_err();
        assert!(err.contains("UnknownCustomClass.Attributes"), "unexpected error: {err}");
        // Regular properties or non-simple explicit attributes must NOT skip rbx_binary roundtrip
        for json in [
            r#"{"className":"Part","properties":{"Position":[1,2,3],"Color":[1,0,0]}}"#,
            r#"{"className":"RemoteEvent","attributes":{"Tint":{"Color3":[0.5,0.25,0.1]}}}"#,
        ] {
            let model: JsonModel = super::super::data_files::read_json_as(json.as_bytes()).unwrap();
            let (_, simple) = build(model, "Top".to_string()).unwrap();
            assert!(!simple, "expected rbx_binary roundtrip for {json}");
        }
        // Meta simple fast path matches written()
        let meta_bytes = br#"{"ignoreUnknownInstances":true,"attributes":{"Feature":7,"Active":true,"Name":"hero"}}"#;
        let meta_fast = Meta::read(meta_bytes, false).unwrap().model("ModuleScript", "Mod").ok().unwrap();
        let mut builder = InstanceBuilder::new("ModuleScript").with_name("Mod");
        let mut attrs = Attributes::new();
        attrs.insert("Active".into(), Variant::Bool(true));
        attrs.insert("Feature".into(), Variant::Float64(7.0));
        attrs.insert("Name".into(), Variant::String("hero".into()));
        builder.add_property("Attributes", attrs);
        let meta_ref = written(builder).unwrap();
        let plan_fast = ModelPlan::new(&reflection, &meta_fast, meta_fast.root().children());
        let plan_ref = ModelPlan::new(&reflection, &meta_ref, meta_ref.root().children());
        assert_eq!(format!("{plan_fast:?}"), format!("{plan_ref:?}"));
    }
}
