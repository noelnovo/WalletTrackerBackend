use crate::{Error, bad};
use chrono::NaiveDate;
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

pub fn identifier(value: &Value) -> Result<&str, Error> {
    value
        .as_str()
        .filter(|s| Uuid::parse_str(s).is_ok_and(|id| id.to_string() == *s))
        .ok_or(bad("Expected a canonical UUID"))
}

fn label(value: &Value, max: usize) -> Result<&str, Error> {
    value
        .as_str()
        .filter(|s| s.chars().count() <= max)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(bad("Missing or too long text"))
}

fn note(value: &Value, max: usize) -> Result<&str, Error> {
    value
        .get("description")
        .map_or(Some(""), Value::as_str)
        .filter(|s| s.chars().count() <= max)
        .map(str::trim)
        .ok_or(bad("Invalid description"))
}

fn date(value: &str) -> Result<&str, Error> {
    if value.len() == 10
        && !value.starts_with("0000")
        && NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok_and(|d| d.to_string() == value)
    {
        Ok(value)
    } else {
        Err(bad("Expected ISO date"))
    }
}

fn amount(p: &Value, max: i64) -> Result<i64, Error> {
    p["amount_minor"]
        .as_i64()
        .filter(|n| (1..=max).contains(n))
        .ok_or(bad("Integer outside allowed range"))
}

fn bill(p: &Value, total: i64, result: &mut Value) -> Result<(), Error> {
    let people = p["participants"]
        .as_array()
        .filter(|v| (2..=100).contains(&v.len()))
        .ok_or(bad("A bill needs 2–100 people"))?;
    let names = people
        .iter()
        .map(|v| label(v, 80))
        .collect::<Result<Vec<_>, _>>()?;
    if names
        .iter()
        .map(|s| s.to_lowercase())
        .collect::<HashSet<_>>()
        .len()
        != names.len()
    {
        return Err(bad("Use unique participant names"));
    }
    let payer = label(&p["paid_by"], 80)?;
    if !names.contains(&payer) {
        return Err(bad("The payer must be a participant"));
    }
    let mut remaining = total;
    let mut assigned = vec![0; names.len()];
    let mut extras = Vec::new();
    if let Some(items) = p.get("extras") {
        for item in items
            .as_array()
            .filter(|v| v.len() <= 100)
            .ok_or(bad("Use at most 100 extras"))?
        {
            let cost = amount(item, total)?;
            let person = label(&item["participant"], 80)?;
            let index = names
                .iter()
                .position(|&s| s == person)
                .ok_or(bad("Choose who had each extra"))?;
            remaining -= cost;
            if remaining < 0 {
                return Err(bad("Extras cannot exceed the bill total"));
            }
            assigned[index] += cost;
            extras.push(
                json!({"description":note(item, 80)?,"amount_minor":cost,"participant":person}),
            );
        }
    }
    let n = names.len() as i64;
    let shares: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let cents = assigned[i] + remaining / n + i64::from((i as i64) < remaining % n);
            json!({"name":name,"amount_minor":cents})
        })
        .collect();
    result["participants"] = json!(names);
    result["paid_by"] = json!(payer);
    result["extras"] = json!(extras);
    result["shares"] = json!(shares);
    Ok(())
}

pub fn payload(kind: &str, p: &Value, currencies: &[Value]) -> Result<Value, Error> {
    if !p.is_object() {
        return Err(bad("Expected an object payload"));
    }
    if matches!(kind, "category" | "person") {
        return Ok(json!({"name":label(&p["name"], 80)?}));
    }
    let total = amount(p, 99_999_999_999)?;
    let currency = p
        .get("currency")
        .map_or(Some("EUR"), Value::as_str)
        .filter(|s| currencies.iter().any(|c| c == *s))
        .ok_or(bad("Unsupported currency"))?;
    let day = date(p["date"].as_str().unwrap_or_default())?;
    let mut result = json!({"date":day,"amount_minor":total,"currency":currency});
    match kind {
        "debt" => {
            let paid = p
                .get("paid")
                .map_or(Some(false), Value::as_bool)
                .ok_or(bad("Expected a boolean paid flag"))?;
            let when = p
                .get("paid_date")
                .map_or(Some(""), Value::as_str)
                .ok_or(bad("Expected ISO paid date"))?;
            if !when.is_empty() {
                date(when)?;
            }
            result["paid"] = json!(paid);
            result["paid_date"] = json!(if paid { when } else { "" });
            result["person_id"] = json!(identifier(&p["person_id"])?);
            result["person"] = json!(label(&p["person"], 80)?);
            result["description"] = json!(note(p, 255)?);
        }
        "expense" | "bill" => {
            result["description"] = json!(label(&p["description"], 255)?);
            if kind == "bill" {
                bill(p, total, &mut result)?;
            } else {
                result["category_id"] = json!(identifier(&p["category_id"])?);
            }
        }
        _ => return Err(bad("Unknown record kind")),
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_conserves_minor_units() {
        for total in [1, 2, 3, 4, 1001, 99_999_999_999_i64] {
            let p = json!({"participants":[" A ","B","C"],"paid_by":"B","date":"2024-02-29",
                "description":"Lunch","amount_minor":total,"extras":[{"participant":"C","amount_minor":1}]});
            let result = payload("bill", &p, &[json!("EUR")]).unwrap();
            let shares = result["shares"].as_array().unwrap();
            assert_eq!(
                shares
                    .iter()
                    .map(|s| s["amount_minor"].as_i64().unwrap())
                    .sum::<i64>(),
                total
            );
            assert_eq!(shares[0]["amount_minor"], (total + 1) / 3);
            assert_eq!(shares[2]["amount_minor"], (total - 1) / 3 + 1);
        }
    }

    #[test]
    fn debt_currency_paid_date_and_optional_note() {
        let mut p = json!({"date":"2026-11-05","person":" Alex ","person_id":Uuid::new_v4().to_string(),
            "currency":"CHF","amount_minor":50,"paid_date":"2026-11-06"});
        assert!(payload("debt", &p, &[json!("EUR")]).is_err());
        let currencies = [json!("CHF")];
        let unpaid = payload("debt", &p, &currencies).unwrap();
        assert_eq!(unpaid["person"], "Alex");
        assert_eq!(unpaid["description"], "");
        assert_eq!(unpaid["paid_date"], "");
        p["paid"] = json!(true);
        assert_eq!(
            payload("debt", &p, &currencies).unwrap()["paid_date"],
            "2026-11-06"
        );
        p["paid"] = json!(1);
        assert!(payload("debt", &p, &currencies).is_err());
    }

    #[test]
    fn reject_duplicate_people_and_excess_extras() {
        let mut p = json!({"participants":["A"," a "],"paid_by":"A","date":"2024-02-29",
            "description":"Lunch","amount_minor":100});
        let currencies = [json!("EUR")];
        assert!(payload("bill", &p, &currencies).is_err());
        p["participants"][1] = json!("B");
        p["extras"] =
            json!([{"participant":"A","amount_minor":60},{"participant":"B","amount_minor":41}]);
        assert!(payload("bill", &p, &currencies).is_err());
        p["extras"][1]["amount_minor"] = json!(40);
        let result = payload("bill", &p, &currencies).unwrap();
        assert_eq!(result["shares"][1]["amount_minor"], 40);
    }

    #[test]
    fn reject_lossy_numbers_and_invalid_dates() {
        for n in [
            json!(1.0),
            json!(true),
            json!(0),
            json!(100_000_000_000_i64),
        ] {
            assert!(amount(&json!({"amount_minor":n}), 99_999_999_999).is_err());
        }
        for d in ["2023-02-29", "0000-01-01", "2025-1-01"] {
            assert!(date(d).is_err());
        }
    }

    #[test]
    fn malformed_extras_rejected_without_normalizing_types() {
        let mut p = json!({"amount_minor":1000,"currency":"EUR","date":"2026-11-05","description":"Dinner","participants":["A","B"],"paid_by":"A"});
        let extra = |n: Value| json!([{"amount_minor":n,"participant":"A"}]);
        for items in [
            Value::Null,
            json!({}),
            json!(["invalid"]),
            extra(json!(true)),
            extra(json!(0)),
            extra(json!(-1)),
            extra(json!(1001)),
            extra(json!(1.5)),
            json!([{"amount_minor":700,"participant":"A"},{"amount_minor":301,"participant":"B"}]),
            json!([{"amount_minor":100,"participant":"Unknown"}]),
            json!([{"amount_minor":100,"participant":"A","description":123}]),
            json!([{"amount_minor":100,"participant":"A","description":"X".repeat(81)}]),
            Value::Array(vec![json!({"amount_minor":1,"participant":"A"}); 101]),
        ] {
            p["extras"] = items;
            assert!(payload("bill", &p, &[json!("EUR")]).is_err());
        }
    }
    #[test]
    fn malformed_debts_people_and_kinds_rejected() {
        let c = [json!("EUR")];
        let base = json!({"person_id":Uuid::new_v4().to_string(),"person":"Alex","amount_minor":1500,"currency":"EUR","date":"2026-11-05","paid":true});
        for (key, v) in [
            ("person_id", json!("not-a-uuid")),
            ("person_id", Value::Null),
            ("person", json!("")),
            ("person", json!("X".repeat(81))),
            ("amount_minor", json!(0)),
            ("amount_minor", json!(true)),
            ("currency", json!("CHF")),
            ("date", json!("2026-13-40")),
            ("paid", json!("yes")),
            ("paid_date", json!("05-11-2026")),
            ("description", json!("X".repeat(256))),
        ] {
            let mut invalid = base.clone();
            invalid[key] = v;
            assert!(payload("debt", &invalid, &c).is_err());
        }
        for kind in ["category", "person", "", "loan", "unknown"] {
            assert!(payload(kind, &json!({"name":" "}), &c).is_err());
        }
    }
}
