use serde::{Deserialize, Serialize};
use strum::{Display, EnumString};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CategoryId(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum CategoryKind {
    Income,
    Expense,
    Transfer,
    Investment,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Category {
    pub id: CategoryId,
    pub parent_id: Option<CategoryId>,
    pub name: String,
    pub kind: CategoryKind,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_kind_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&CategoryKind::Investment).unwrap(),
            "\"investment\""
        );
    }

    #[test]
    fn category_kind_from_str_roundtrip() {
        for kind in [
            CategoryKind::Income,
            CategoryKind::Expense,
            CategoryKind::Transfer,
            CategoryKind::Investment,
        ] {
            let s = kind.to_string();
            let parsed: CategoryKind = s.parse().unwrap();
            assert_eq!(parsed, kind);
        }
    }

    #[test]
    fn category_kind_rejects_unknown() {
        assert!("dividends".parse::<CategoryKind>().is_err());
    }

    #[test]
    fn category_roundtrip_with_parent() {
        let c = Category {
            id: CategoryId(2),
            parent_id: Some(CategoryId(1)),
            name: "Groceries".into(),
            kind: CategoryKind::Expense,
        };
        let s = serde_json::to_string(&c).unwrap();
        let back: Category = serde_json::from_str(&s).unwrap();
        assert_eq!(back.id.0, 2);
        assert_eq!(back.parent_id.unwrap().0, 1);
        assert!(matches!(back.kind, CategoryKind::Expense));
    }
}
