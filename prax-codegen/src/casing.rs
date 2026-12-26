//! Case conversion for identifiers.
//!
//! Since 0.9, `convert_case` keeps the empty words that leading, trailing
//! and doubled delimiters make: `_id` in camel case is `Id`, and `user__id`
//! in snake case stays `user__id`. The names prax derives are part of its
//! output, so drop the empty words, as `convert_case` itself did before.

pub(crate) use convert_case::Case;
use convert_case::{Boundary, split};

/// `convert_case::Casing::to_case`, ignoring empty words.
pub(crate) trait Casing {
    /// Convert to `case`.
    fn to_case(&self, case: Case<'_>) -> String;
}

impl<T: AsRef<str> + ?Sized> Casing for T {
    fn to_case(&self, case: Case<'_>) -> String {
        let name = self.as_ref();
        let words: Vec<&str> = split(&name, &Boundary::defaults())
            .into_iter()
            .filter(|word| !word.is_empty())
            .collect();
        case.join(&case.mutate(&words))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_words_on_case_digits_and_delimiters() {
        assert_eq!("HTTPServer2Go".to_case(Case::Snake), "http_server_2_go");
        assert_eq!("created_at".to_case(Case::Camel), "createdAt");
        assert_eq!(
            String::from("order-line").to_case(Case::Pascal),
            "OrderLine"
        );
        assert_eq!("maxRetries".to_case(Case::UpperSnake), "MAX_RETRIES");
    }

    #[test]
    fn ignores_empty_words() {
        assert_eq!("_id".to_case(Case::Snake), "id");
        assert_eq!("_id".to_case(Case::Camel), "id");
        assert_eq!("user__id_".to_case(Case::Snake), "user_id");
        assert_eq!("__".to_case(Case::Pascal), "");
    }
}
