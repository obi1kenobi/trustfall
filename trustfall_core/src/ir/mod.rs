//! Trustfall intermediate representation (IR)

use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::BTreeMap,
    fmt::Debug,
    num::NonZeroUsize,
    ops::Index,
    sync::{Arc, OnceLock},
};

use serde::{Deserialize, Serialize};

pub use self::indexed::{EdgeKind, IndexedQuery, InvalidIRQueryError, Output};
pub use self::types::{NamedTypedValue, Type};
pub use self::value::{FieldValue, TransparentValue};

mod indexed;
mod types;
pub mod value;

pub(crate) const TYPENAME_META_FIELD: &str = "__typename";

/// Unique vertex ID identifying a specific vertex in a Trustfall query
#[doc(alias("vertex", "node"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Vid(pub(crate) NonZeroUsize);

impl Vid {
    pub fn new(id: NonZeroUsize) -> Vid {
        Vid(id)
    }
}

/// Unique edge ID identifying a specific edge in a Trustfall query
#[doc(alias = "edge")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Eid(pub(crate) NonZeroUsize);

impl Eid {
    pub fn new(id: NonZeroUsize) -> Eid {
        Eid(id)
    }
}

/// Parameter values for an edge expansion.
///
/// Passed as an argument to the [`Adapter::resolve_starting_vertices`] and
/// [`Adapter::resolve_neighbors`] functions. In those cases, the caller guarantees that
/// all edge parameters marked as required in the schema are included in
/// the [`EdgeParameters`] value.
///
/// [`Adapter::resolve_starting_vertices`]: crate::interpreter::Adapter::resolve_neighbors
/// [`Adapter::resolve_neighbors`]: crate::interpreter::Adapter::resolve_neighbors
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeParameters {
    pub(crate) contents: Arc<BTreeMap<Arc<str>, FieldValue>>,
}

impl EdgeParameters {
    pub(crate) fn new(contents: Arc<BTreeMap<Arc<str>, FieldValue>>) -> Self {
        Self { contents }
    }

    /// Gets the value of the edge parameter by this name.
    ///
    /// Returns `None` if the edge parameter was not present.
    /// Returns the default value if the query did not set a value but the edge parameter
    /// defined a default value.
    pub fn get(&self, name: &str) -> Option<&FieldValue> {
        self.contents.get(name)
    }

    /// Iterates through all the edge parameters and their values.
    pub fn iter(&self) -> impl Iterator<Item = (&'_ Arc<str>, &'_ FieldValue)> + '_ {
        self.contents.iter()
    }

    /// Returns `true` if the edge has any parameters, and `false` otherwise.
    pub fn is_empty(&self) -> bool {
        self.contents.is_empty()
    }
}

/// Enable indexing into [`EdgeParameters`] values: `parameters["param_name"]`
impl<'a> Index<&'a str> for EdgeParameters {
    type Output = FieldValue;

    fn index(&self, index: &'a str) -> &Self::Output {
        &self.contents[index]
    }
}

/// A query's root selection or the body of a `@fold`.
///
/// Each component records its root [`Vid`] and maps of its vertices, edges,
/// folds, and property outputs. Each fold contains a child component and
/// records its own [fold-specific outputs](IRFold::fold_specific_outputs).
///
/// # Traversal order
///
/// Within each component, traversal starts at [`Self::root`] and visits
/// edges and folds together in increasing [`Eid`] order. Each step must
/// start at the root or a vertex reached by an earlier edge in this component.
/// Each step introduces a new vertex whose [`Vid`] must exceed the source's
/// `Vid` and equal the step's `Eid` plus one. IDs may have gaps.
/// Hints use `Vid` order to determine which tagged values are available.
///
/// An edge stays in this component and leaves its destination active.
/// Every vertex except the root must be the destination of such an edge.
/// A fold visits its destination as the root of a child component and
/// leaves its source active in the parent. In `Eid` order, all steps in the
/// child subtree must follow the fold and precede the parent's next step.
/// Lazy evaluation can interleave resolver calls from different components.
///
/// An `@optional` edge and all steps in its subtree must be consecutive in
/// traversal order. If the edge is missing, the interpreter still knows the
/// active `Vid` even though there is no data vertex.
///
/// Before activating its source, `@recurse` saves a marker if the active
/// vertex is absent. Keeping the subtree together ensures that whenever
/// the source is missing, the active vertex is already absent and the
/// interpreter saves the marker needed to restore `None` after recursion.
///
/// A filter may use only tags defined on its own vertex or earlier in the
/// same component or an enclosing one. A fold imports the tags listed in
/// [`IRFold::imported_tags`] before visiting its body. The fold's post-filters
/// run in the parent component. A tag on the fold's count becomes available
/// there after the fold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IRQueryComponent {
    /// The [Vid] of the root, or entry point, of the component.
    /// It must be a key in [`Self::vertices`].
    pub root: Vid,

    /// Each key must equal the corresponding [`IRVertex::vid`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vertices: BTreeMap<Vid, IRVertex>,

    /// Each key must equal the corresponding [`IREdge::eid`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub edges: BTreeMap<Eid, Arc<IREdge>>,

    /// Each key must equal the corresponding [`IRFold::eid`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub folds: BTreeMap<Eid, Arc<IRFold>>,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outputs: BTreeMap<Arc<str>, ContextField>,
}

/// Intermediate representation of a query
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IRQuery {
    pub root_name: Arc<str>,

    #[serde(default, skip_serializing_if = "EdgeParameters::is_empty")]
    pub root_parameters: EdgeParameters,

    pub root_component: Arc<IRQueryComponent>,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variables: BTreeMap<Arc<str>, Type>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IREdge {
    pub eid: Eid,
    pub from_vid: Vid,
    pub to_vid: Vid,
    pub edge_name: Arc<str>,

    #[serde(default, skip_serializing_if = "EdgeParameters::is_empty")]
    pub parameters: EdgeParameters,

    /// Indicating if this edge is optional.
    ///
    /// Corresponds to the `@optional` directive.
    #[serde(default = "default_optional", skip_serializing_if = "is_false")]
    pub optional: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recursive: Option<Recursive>,
}

fn default_optional() -> bool {
    false
}

fn is_false(b: &bool) -> bool {
    !b
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recursive {
    pub depth: NonZeroUsize,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coerce_to: Option<Arc<str>>,
}

impl Recursive {
    pub fn new(depth: NonZeroUsize, coerce_to: Option<Arc<str>>) -> Self {
        Self { depth, coerce_to }
    }
}

/// Representation of a vertex (node) in the Trustfall intermediate
/// representation (IR).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IRVertex {
    pub vid: Vid,

    /// The name of the type of the vertex as a string.
    pub type_name: Arc<str>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coerced_from_type: Option<Arc<str>>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<Operation<LocalField, Argument>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IRFold {
    pub eid: Eid,
    pub from_vid: Vid,
    pub to_vid: Vid,
    pub edge_name: Arc<str>,

    #[serde(default, skip_serializing_if = "EdgeParameters::is_empty")]
    pub parameters: EdgeParameters,

    pub component: Arc<IRQueryComponent>,

    /// Tags from the directly-enclosing component whose values are needed
    /// inside this fold's component or one of its subcomponents.
    /// Each field appears at most once, even if several tags or filters refer to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub imported_tags: Vec<FieldRef>,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fold_specific_outputs: BTreeMap<Arc<str>, FoldSpecificFieldKind>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub post_filters: Vec<Operation<FoldSpecificFieldKind, Argument>>,
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum FoldSpecificFieldKind {
    Count, // Represents the number of elements in an IRFold's component.
}

static NON_NULL_INT_TYPE: OnceLock<Type> = OnceLock::new();

impl FoldSpecificFieldKind {
    pub fn field_type(&self) -> &Type {
        match self {
            Self::Count => NON_NULL_INT_TYPE.get_or_init(|| Type::new_named_type("Int", false)),
        }
    }

    pub fn field_name(&self) -> &str {
        match self {
            FoldSpecificFieldKind::Count => "@fold.count",
        }
    }

    pub fn transform_suffix(&self) -> &str {
        match self {
            FoldSpecificFieldKind::Count => "count",
        }
    }
}

/// A field of the fold identified by [`Self::fold_eid`].
/// Its [`Self::fold_root_vid`] must equal that fold's [`IRFold::to_vid`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldSpecificField {
    // uniquely identifies the fold
    pub fold_eid: Eid,

    // Hints use this ID to tell when the fold's count is available.
    // Whether the fold lies in a missing `@optional` scope is recorded
    // separately in the context's fold data under `fold_eid`.
    pub fold_root_vid: Vid,

    pub kind: FoldSpecificFieldKind,
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransformationKind {
    Count,
}

#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FieldRef {
    ContextField(ContextField),
    FoldSpecificField(FoldSpecificField),
}

impl Ord for FieldRef {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (FieldRef::ContextField(f1), FieldRef::ContextField(f2)) => f1
                .vertex_id
                .cmp(&f2.vertex_id)
                .then(f1.field_name.as_ref().cmp(f2.field_name.as_ref())),
            (FieldRef::ContextField(_), FieldRef::FoldSpecificField(_)) => Ordering::Less,
            (FieldRef::FoldSpecificField(_), FieldRef::ContextField(_)) => Ordering::Greater,
            (FieldRef::FoldSpecificField(f1), FieldRef::FoldSpecificField(f2)) => {
                f1.fold_eid.cmp(&f2.fold_eid).then(f1.kind.cmp(&f2.kind))
            }
        }
    }
}

impl PartialOrd for FieldRef {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl From<ContextField> for FieldRef {
    fn from(c: ContextField) -> Self {
        Self::ContextField(c)
    }
}

impl From<FoldSpecificField> for FieldRef {
    fn from(f: FoldSpecificField) -> Self {
        Self::FoldSpecificField(f)
    }
}

impl FieldRef {
    pub fn field_type(&self) -> &Type {
        match self {
            FieldRef::ContextField(c) => &c.field_type,
            FieldRef::FoldSpecificField(f) => f.kind.field_type(),
        }
    }

    pub fn field_name(&self) -> &str {
        match self {
            FieldRef::ContextField(c) => c.field_name.as_ref(),
            FieldRef::FoldSpecificField(f) => f.kind.field_name(),
        }
    }

    /// The vertex ID at which this reference is considered defined.
    pub fn defined_at(&self) -> Vid {
        match self {
            FieldRef::ContextField(c) => c.vertex_id,
            FieldRef::FoldSpecificField(f) => f.fold_root_vid,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Argument {
    Tag(FieldRef),
    Variable(VariableRef),
}

impl Argument {
    pub(crate) fn as_tag(&self) -> Option<&FieldRef> {
        match self {
            Argument::Tag(t) => Some(t),
            Argument::Variable(_) => None,
        }
    }

    pub(crate) fn evaluate_statically<'a>(
        &self,
        query_variables: &'a BTreeMap<Arc<str>, FieldValue>,
    ) -> Option<Cow<'a, FieldValue>> {
        match self {
            Argument::Tag(..) => None,
            Argument::Variable(var) => {
                Some(Cow::Borrowed(&query_variables[var.variable_name.as_ref()]))
            }
        }
    }
}

/// Operations that can be made in the graph.
///
/// In a Trustfall query, the `@filter` directive produces `Operation` values:
/// ```graphql
/// name @filter(op: "=", value: ["$input"])
/// ```
/// would produce the `Operation::Equals` variant, for example.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operation<LeftT, RightT>
where
    LeftT: Debug + Clone + PartialEq + Eq,
    RightT: Debug + Clone + PartialEq + Eq,
{
    IsNull(LeftT),
    IsNotNull(LeftT),
    Equals(LeftT, RightT),
    NotEquals(LeftT, RightT),
    LessThan(LeftT, RightT),
    LessThanOrEqual(LeftT, RightT),
    GreaterThan(LeftT, RightT),
    GreaterThanOrEqual(LeftT, RightT),
    Contains(LeftT, RightT),
    NotContains(LeftT, RightT),
    OneOf(LeftT, RightT),
    NotOneOf(LeftT, RightT),
    HasPrefix(LeftT, RightT),
    NotHasPrefix(LeftT, RightT),
    HasSuffix(LeftT, RightT),
    NotHasSuffix(LeftT, RightT),
    HasSubstring(LeftT, RightT),
    NotHasSubstring(LeftT, RightT),
    RegexMatches(LeftT, RightT),
    NotRegexMatches(LeftT, RightT),
}

impl<LeftT, RightT> Operation<LeftT, RightT>
where
    LeftT: Debug + Clone + PartialEq + Eq,
    RightT: Debug + Clone + PartialEq + Eq,
{
    pub(crate) fn left(&self) -> &LeftT {
        match self {
            Operation::IsNull(left) => left,
            Operation::IsNotNull(left) => left,
            Operation::Equals(left, _) => left,
            Operation::NotEquals(left, _) => left,
            Operation::LessThan(left, _) => left,
            Operation::LessThanOrEqual(left, _) => left,
            Operation::GreaterThan(left, _) => left,
            Operation::GreaterThanOrEqual(left, _) => left,
            Operation::Contains(left, _) => left,
            Operation::NotContains(left, _) => left,
            Operation::OneOf(left, _) => left,
            Operation::NotOneOf(left, _) => left,
            Operation::HasPrefix(left, _) => left,
            Operation::NotHasPrefix(left, _) => left,
            Operation::HasSuffix(left, _) => left,
            Operation::NotHasSuffix(left, _) => left,
            Operation::HasSubstring(left, _) => left,
            Operation::NotHasSubstring(left, _) => left,
            Operation::RegexMatches(left, _) => left,
            Operation::NotRegexMatches(left, _) => left,
        }
    }

    pub(crate) fn right(&self) -> Option<&RightT> {
        match self {
            Operation::IsNull(_) | Operation::IsNotNull(_) => None,
            Operation::Equals(_, right) => Some(right),
            Operation::NotEquals(_, right) => Some(right),
            Operation::LessThan(_, right) => Some(right),
            Operation::LessThanOrEqual(_, right) => Some(right),
            Operation::GreaterThan(_, right) => Some(right),
            Operation::GreaterThanOrEqual(_, right) => Some(right),
            Operation::Contains(_, right) => Some(right),
            Operation::NotContains(_, right) => Some(right),
            Operation::OneOf(_, right) => Some(right),
            Operation::NotOneOf(_, right) => Some(right),
            Operation::HasPrefix(_, right) => Some(right),
            Operation::NotHasPrefix(_, right) => Some(right),
            Operation::HasSuffix(_, right) => Some(right),
            Operation::NotHasSuffix(_, right) => Some(right),
            Operation::HasSubstring(_, right) => Some(right),
            Operation::NotHasSubstring(_, right) => Some(right),
            Operation::RegexMatches(_, right) => Some(right),
            Operation::NotRegexMatches(_, right) => Some(right),
        }
    }

    /// The operation name, as it would have appeared in the `@filter` directive `op` argument.
    pub(crate) fn operation_name(&self) -> &'static str {
        match self {
            Operation::IsNull(..) => "is_null",
            Operation::IsNotNull(..) => "is_not_null",
            Operation::Equals(..) => "=",
            Operation::NotEquals(..) => "!=",
            Operation::LessThan(..) => "<",
            Operation::LessThanOrEqual(..) => "<=",
            Operation::GreaterThan(..) => ">",
            Operation::GreaterThanOrEqual(..) => ">=",
            Operation::Contains(..) => "contains",
            Operation::NotContains(..) => "not_contains",
            Operation::OneOf(..) => "one_of",
            Operation::NotOneOf(..) => "not_one_of",
            Operation::HasPrefix(..) => "has_prefix",
            Operation::NotHasPrefix(..) => "not_has_prefix",
            Operation::HasSuffix(..) => "has_suffix",
            Operation::NotHasSuffix(..) => "not_has_suffix",
            Operation::HasSubstring(..) => "has_substring",
            Operation::NotHasSubstring(..) => "not_has_substring",
            Operation::RegexMatches(..) => "regex",
            Operation::NotRegexMatches(..) => "not_regex",
        }
    }

    pub(crate) fn map<'a, LeftF, LeftOutT, RightF, RightOutT>(
        &'a self,
        map_left: LeftF,
        map_right: RightF,
    ) -> Operation<LeftOutT, RightOutT>
    where
        LeftOutT: Debug + Clone + PartialEq + Eq,
        RightOutT: Debug + Clone + PartialEq + Eq,
        LeftF: FnOnce(&'a LeftT) -> LeftOutT,
        RightF: FnOnce(&'a RightT) -> RightOutT,
    {
        match self {
            Operation::IsNull(left) => Operation::IsNull(map_left(left)),
            Operation::IsNotNull(left) => Operation::IsNotNull(map_left(left)),
            Operation::Equals(left, right) => Operation::Equals(map_left(left), map_right(right)),
            Operation::NotEquals(left, right) => {
                Operation::NotEquals(map_left(left), map_right(right))
            }
            Operation::LessThan(left, right) => {
                Operation::LessThan(map_left(left), map_right(right))
            }
            Operation::LessThanOrEqual(left, right) => {
                Operation::LessThanOrEqual(map_left(left), map_right(right))
            }
            Operation::GreaterThan(left, right) => {
                Operation::GreaterThan(map_left(left), map_right(right))
            }
            Operation::GreaterThanOrEqual(left, right) => {
                Operation::GreaterThanOrEqual(map_left(left), map_right(right))
            }
            Operation::Contains(left, right) => {
                Operation::Contains(map_left(left), map_right(right))
            }
            Operation::NotContains(left, right) => {
                Operation::NotContains(map_left(left), map_right(right))
            }
            Operation::OneOf(left, right) => Operation::OneOf(map_left(left), map_right(right)),
            Operation::NotOneOf(left, right) => {
                Operation::NotOneOf(map_left(left), map_right(right))
            }
            Operation::HasPrefix(left, right) => {
                Operation::HasPrefix(map_left(left), map_right(right))
            }
            Operation::NotHasPrefix(left, right) => {
                Operation::NotHasPrefix(map_left(left), map_right(right))
            }
            Operation::HasSuffix(left, right) => {
                Operation::HasSuffix(map_left(left), map_right(right))
            }
            Operation::NotHasSuffix(left, right) => {
                Operation::NotHasSuffix(map_left(left), map_right(right))
            }
            Operation::HasSubstring(left, right) => {
                Operation::HasSubstring(map_left(left), map_right(right))
            }
            Operation::NotHasSubstring(left, right) => {
                Operation::NotHasSubstring(map_left(left), map_right(right))
            }
            Operation::RegexMatches(left, right) => {
                Operation::RegexMatches(map_left(left), map_right(right))
            }
            Operation::NotRegexMatches(left, right) => {
                Operation::NotRegexMatches(map_left(left), map_right(right))
            }
        }
    }

    pub(crate) fn try_map<LeftF, LeftOutT, RightF, RightOutT, Err>(
        &self,
        map_left: LeftF,
        map_right: RightF,
    ) -> Result<Operation<LeftOutT, RightOutT>, Err>
    where
        LeftOutT: Debug + Clone + PartialEq + Eq,
        RightOutT: Debug + Clone + PartialEq + Eq,
        LeftF: FnOnce(&LeftT) -> Result<LeftOutT, Err>,
        RightF: FnOnce(&RightT) -> Result<RightOutT, Err>,
    {
        Ok(match self {
            Operation::IsNull(left) => Operation::IsNull(map_left(left)?),
            Operation::IsNotNull(left) => Operation::IsNotNull(map_left(left)?),
            Operation::Equals(left, right) => Operation::Equals(map_left(left)?, map_right(right)?),
            Operation::NotEquals(left, right) => {
                Operation::NotEquals(map_left(left)?, map_right(right)?)
            }
            Operation::LessThan(left, right) => {
                Operation::LessThan(map_left(left)?, map_right(right)?)
            }
            Operation::LessThanOrEqual(left, right) => {
                Operation::LessThanOrEqual(map_left(left)?, map_right(right)?)
            }
            Operation::GreaterThan(left, right) => {
                Operation::GreaterThan(map_left(left)?, map_right(right)?)
            }
            Operation::GreaterThanOrEqual(left, right) => {
                Operation::GreaterThanOrEqual(map_left(left)?, map_right(right)?)
            }
            Operation::Contains(left, right) => {
                Operation::Contains(map_left(left)?, map_right(right)?)
            }
            Operation::NotContains(left, right) => {
                Operation::NotContains(map_left(left)?, map_right(right)?)
            }
            Operation::OneOf(left, right) => Operation::OneOf(map_left(left)?, map_right(right)?),
            Operation::NotOneOf(left, right) => {
                Operation::NotOneOf(map_left(left)?, map_right(right)?)
            }
            Operation::HasPrefix(left, right) => {
                Operation::HasPrefix(map_left(left)?, map_right(right)?)
            }
            Operation::NotHasPrefix(left, right) => {
                Operation::NotHasPrefix(map_left(left)?, map_right(right)?)
            }
            Operation::HasSuffix(left, right) => {
                Operation::HasSuffix(map_left(left)?, map_right(right)?)
            }
            Operation::NotHasSuffix(left, right) => {
                Operation::NotHasSuffix(map_left(left)?, map_right(right)?)
            }
            Operation::HasSubstring(left, right) => {
                Operation::HasSubstring(map_left(left)?, map_right(right)?)
            }
            Operation::NotHasSubstring(left, right) => {
                Operation::NotHasSubstring(map_left(left)?, map_right(right)?)
            }
            Operation::RegexMatches(left, right) => {
                Operation::RegexMatches(map_left(left)?, map_right(right)?)
            }
            Operation::NotRegexMatches(left, right) => {
                Operation::NotRegexMatches(map_left(left)?, map_right(right)?)
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextField {
    pub vertex_id: Vid,

    pub field_name: Arc<str>,

    pub field_type: Type,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalField {
    pub field_name: Arc<str>,

    pub field_type: Type,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableRef {
    pub variable_name: Arc<str>,

    pub variable_type: Type,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::FieldValue;

    fn serialize_then_deserialize(value: &FieldValue) -> FieldValue {
        ron::from_str(ron::to_string(value).unwrap().as_str()).unwrap()
    }

    #[test]
    fn serialize_then_deserialize_enum() {
        let value = FieldValue::Enum("foo".into());
        let deserialized: FieldValue = serialize_then_deserialize(&value);
        assert_eq!(value, deserialized, "Serialized as: {}", ron::to_string(&value).unwrap());
    }

    #[test]
    fn serialize_then_deserialize_list() {
        let value = FieldValue::List(Arc::new([
            FieldValue::Int64(1),
            FieldValue::Int64(2),
            FieldValue::String("foo".into()),
        ]));
        let deserialized: FieldValue = serialize_then_deserialize(&value);
        assert_eq!(value, deserialized, "Serialized as: {}", ron::to_string(&value).unwrap());
    }

    #[test]
    fn serialize_then_deserialize_float() {
        let value = FieldValue::Float64(1.0);
        let deserialized: FieldValue = serialize_then_deserialize(&value);
        assert_eq!(value, deserialized, "Serialized as: {}", ron::to_string(&value).unwrap());
    }

    #[test]
    fn serialize_then_deserialize_i64() {
        let value = FieldValue::Int64(-123);
        let deserialized: FieldValue = serialize_then_deserialize(&value);
        assert_eq!(value, deserialized, "Serialized as: {}", ron::to_string(&value).unwrap());
    }

    #[test]
    fn serialize_then_deserialize_u64() {
        let value = FieldValue::Uint64((i64::MAX as u64) + 1);
        let deserialized: FieldValue = serialize_then_deserialize(&value);
        assert_eq!(value, deserialized, "Serialized as: {}", ron::to_string(&value).unwrap());
    }
}
