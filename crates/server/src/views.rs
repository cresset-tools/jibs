//! Views of the source schema, sent as views rather than as tables.
//!
//! A view has no rows of its own. Copying what it shows into a table freezes
//! it (Magento's `inventory_stock_1` stops following the stock), and a local
//! view of the same name made the copy fail. The client creates the view
//! itself, after the tables it reads from.

use std::sync::OnceLock;

use regex::Regex;

/// `SHOW CREATE VIEW` without its `DEFINER=user@host` clause: the source's
/// definer usually doesn't exist on the target, and naming another user takes
/// privileges a local import doesn't have. Without the clause the view is
/// owned by whoever creates it. `ALGORITHM` and `SQL SECURITY` are kept.
pub fn without_definer(statement: &str) -> String {
    static DEFINER: OnceLock<Regex> = OnceLock::new();
    let definer = DEFINER.get_or_init(|| {
        // A user or host part is a backquoted, quoted or bare word; quotes
        // inside are doubled.
        let part = r#"(?:`(?:[^`]|``)*`|'(?:[^']|'')*'|"(?:[^"]|"")*"|[^\s@`'"]+)"#;
        Regex::new(&format!(
            r"(?i)^(\s*CREATE\s+(?:OR\s+REPLACE\s+)?(?:ALGORITHM\s*=\s*\w+\s+)?)DEFINER\s*=\s*{part}(?:\s*@\s*{part})?\s+"
        ))
        .expect("valid regex")
    });
    definer.replace(statement, "$1").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_definer_goes_and_the_rest_stays() {
        assert_eq!(
            without_definer(
                "CREATE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW `order_totals` AS select `orders`.`user_id` AS `user_id` from `orders`"
            ),
            "CREATE ALGORITHM=UNDEFINED SQL SECURITY DEFINER VIEW `order_totals` AS select `orders`.`user_id` AS `user_id` from `orders`"
        );
    }

    #[test]
    fn quoted_and_unusual_definers() {
        assert_eq!(
            without_definer("CREATE DEFINER='app'@'10.0.%' VIEW v AS select 1"),
            "CREATE VIEW v AS select 1"
        );
        assert_eq!(
            without_definer("CREATE DEFINER=`we``ird`@`local host` VIEW v AS select 1"),
            "CREATE VIEW v AS select 1"
        );
        assert_eq!(
            without_definer("CREATE DEFINER=CURRENT_USER SQL SECURITY INVOKER VIEW v AS select 1"),
            "CREATE SQL SECURITY INVOKER VIEW v AS select 1"
        );
    }

    #[test]
    fn a_definer_inside_the_select_is_left_alone() {
        let statement = "CREATE VIEW v AS select 'DEFINER=`x`@`y` ' AS s";
        assert_eq!(without_definer(statement), statement);
    }
}
