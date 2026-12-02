//! Calculs purs de facturation (sans base de données) : arrondis, dates, options, coupons, TVA.
//! Entièrement couverts par des tests unitaires.
use chrono::{Datelike, NaiveDate};
use rust_decimal::prelude::*;
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::Value;

use crate::models::ProductOption;

/// Arrondi commercial à 2 décimales (0,005 -> 0,01).
pub fn round2(d: Decimal) -> Decimal {
    d.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero)
}

/// Parse un montant saisi (« 12,50 », « 12.5 », « 1 200,00 »). `None` si invalide.
pub fn parse_amount(s: &str) -> Option<Decimal> {
    let cleaned: String = s
        .trim()
        .replace(['\u{a0}', ' ', '€', '$'], "")
        .replace(',', ".");
    if cleaned.is_empty() {
        return None;
    }
    Decimal::from_str(&cleaned).ok().map(round2)
}

/// Valeur JSON (chaîne ou nombre) -> Decimal.
pub fn json_decimal(v: Option<&Value>) -> Decimal {
    match v {
        Some(Value::String(s)) => parse_amount(s).unwrap_or_default(),
        Some(Value::Number(n)) => Decimal::from_str(&n.to_string()).unwrap_or_default(),
        _ => Decimal::ZERO,
    }
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    NaiveDate::from_ymd_opt(ny, nm, 1)
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(28)
}

/// Ajoute `months` mois à une date. Si le jour n'existe pas dans le mois cible, on prend le
/// dernier jour du mois (31/01 + 1 mois = 28/02, ou 29/02 une année bissextile).
pub fn add_months(date: NaiveDate, months: u32) -> NaiveDate {
    if months == 0 {
        return date;
    }
    let total = date.year() * 12 + (date.month() as i32 - 1) + months as i32;
    let y = total.div_euclid(12);
    let m = total.rem_euclid(12) as u32 + 1;
    let d = date.day().min(days_in_month(y, m));
    NaiveDate::from_ymd_opt(y, m, d).unwrap_or(date)
}

/// Ajoute `months` mois en conservant le jour d'ancrage de la facturation (`anchor_day`, 1–31) :
/// un service commandé le 31 passe au 28/02 puis revient au 31/03 (au lieu de rester bloqué au 28).
/// L'ancre n'est retenue que si elle est cohérente avec `date` (même jour, ou dernier jour du mois
/// quand l'ancre dépasse la longueur du mois) ; sinon (échéance modifiée à la main) on reprend le jour de `date`.
pub fn add_months_anchored(date: NaiveDate, months: u32, anchor_day: Option<u32>) -> NaiveDate {
    let anchor = effective_anchor(date, anchor_day);
    let shifted = add_months(date, months);
    let d = anchor.min(days_in_month(shifted.year(), shifted.month()));
    NaiveDate::from_ymd_opt(shifted.year(), shifted.month(), d).unwrap_or(shifted)
}

/// Jour d'ancrage effectif pour `date` (voir `add_months_anchored`).
pub fn effective_anchor(date: NaiveDate, anchor_day: Option<u32>) -> u32 {
    match anchor_day.filter(|a| (1..=31).contains(a)) {
        Some(a) if a.min(days_in_month(date.year(), date.month())) == date.day() => a,
        _ => date.day(),
    }
}

/// Retire `months` mois (même règle de fin de mois).
#[allow(dead_code)]
pub fn sub_months(date: NaiveDate, months: u32) -> NaiveDate {
    if months == 0 {
        return date;
    }
    let total = date.year() * 12 + (date.month() as i32 - 1) - months as i32;
    let y = total.div_euclid(12);
    let m = total.rem_euclid(12) as u32 + 1;
    let d = date.day().min(days_in_month(y, m));
    NaiveDate::from_ymd_opt(y, m, d).unwrap_or(date)
}

/// Prochaine échéance après un cycle (None pour un paiement unique).
pub fn add_cycle(date: NaiveDate, cycle: &str) -> Option<NaiveDate> {
    let m = crate::models::cycle_months(cycle);
    (m > 0).then(|| add_months(date, m))
}

/// Prorata : montant × jours restants / jours de la période (arrondi à 2 décimales).
#[allow(dead_code)] // utilisé pour les changements d'offre (upgrade)
pub fn prorata(amount: Decimal, from: NaiveDate, period_start: NaiveDate, period_end: NaiveDate) -> Decimal {
    let total = (period_end - period_start).num_days();
    if total <= 0 {
        return Decimal::ZERO;
    }
    let remaining = (period_end - from).num_days().clamp(0, total);
    round2(amount * Decimal::from(remaining) / Decimal::from(total))
}

/// TVA sur un montant HT (jamais négative).
pub fn tax_amount(subtotal: Decimal, rate: Decimal) -> Decimal {
    if subtotal <= Decimal::ZERO || rate <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    round2(subtotal * rate / Decimal::ONE_HUNDRED)
}

/// Remise d'un coupon sur un montant (bornée au montant).
pub fn coupon_discount(kind: &str, value: Decimal, amount: Decimal) -> Decimal {
    if amount <= Decimal::ZERO || value <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let d = match kind {
        "fixed" => value,
        _ => amount * value.min(Decimal::ONE_HUNDRED) / Decimal::ONE_HUNDRED,
    };
    round2(d.min(amount))
}

fn is_checked(v: &str) -> bool {
    matches!(v.trim().to_lowercase().as_str(), "1" | "on" | "true" | "yes" | "oui")
}

/// Résultat du chiffrage d'une option : libellé lisible et prix pour le cycle.
#[derive(Debug, Clone, PartialEq)]
pub struct OptionPrice {
    pub label: String,
    pub price: Decimal,
    /// valeur normalisée enregistrée dans services.options (None = option non retenue)
    pub value: Option<String>,
}

/// Chiffre une option configurable. Les prix des options sont mensuels : ils sont multipliés
/// par `months` (1 pour un paiement unique).
pub fn price_option(opt: &ProductOption, raw: Option<&str>, months: u32) -> Result<OptionPrice, String> {
    let months = Decimal::from(months.max(1));
    let raw = raw.map(str::trim).filter(|s| !s.is_empty());
    match opt.kind.as_str() {
        "select" => {
            let choices = opt.choices.as_array().cloned().unwrap_or_default();
            let Some(v) = raw else {
                if opt.required {
                    return Err(format!("L'option « {} » est obligatoire.", opt.name));
                }
                return Ok(OptionPrice { label: String::new(), price: Decimal::ZERO, value: None });
            };
            let choice = choices
                .iter()
                .find(|c| crate::models::cfg_str(c, "value").as_deref() == Some(v))
                .ok_or_else(|| format!("Choix invalide pour l'option « {} ».", opt.name))?;
            let unit = json_decimal(choice.get("price"));
            let label = crate::models::cfg_str(choice, "label").unwrap_or_else(|| v.to_string());
            Ok(OptionPrice { label: format!("{} : {}", opt.name, label), price: round2(unit * months), value: Some(v.into()) })
        }
        "number" => {
            let qty: i64 = match raw {
                Some(v) => v.parse().map_err(|_| format!("Quantité invalide pour l'option « {} ».", opt.name))?,
                None if opt.required => return Err(format!("L'option « {} » est obligatoire.", opt.name)),
                None => opt.min_value.unwrap_or(0) as i64,
            };
            if let Some(min) = opt.min_value {
                if qty < min as i64 {
                    return Err(format!("« {} » : minimum {}.", opt.name, min));
                }
            }
            if let Some(max) = opt.max_value {
                if qty > max as i64 {
                    return Err(format!("« {} » : maximum {}.", opt.name, max));
                }
            }
            if qty < 0 {
                return Err(format!("Quantité invalide pour l'option « {} ».", opt.name));
            }
            if qty == 0 {
                return Ok(OptionPrice { label: String::new(), price: Decimal::ZERO, value: Some("0".into()) });
            }
            Ok(OptionPrice {
                label: format!("{} × {}", opt.name, qty),
                price: round2(opt.unit_price * Decimal::from(qty) * months),
                value: Some(qty.to_string()),
            })
        }
        "checkbox" => {
            let on = raw.map(is_checked).unwrap_or(false);
            if !on {
                if opt.required {
                    return Err(format!("L'option « {} » est obligatoire.", opt.name));
                }
                return Ok(OptionPrice { label: String::new(), price: Decimal::ZERO, value: Some("0".into()) });
            }
            let unit = if opt.unit_price > Decimal::ZERO {
                opt.unit_price
            } else {
                opt.choices.as_array().and_then(|a| a.first()).map(|c| json_decimal(c.get("price"))).unwrap_or_default()
            };
            Ok(OptionPrice { label: opt.name.clone(), price: round2(unit * months), value: Some("1".into()) })
        }
        _ => {
            // text : gratuit, simplement enregistré
            match raw {
                None if opt.required => Err(format!("L'option « {} » est obligatoire.", opt.name)),
                None => Ok(OptionPrice { label: String::new(), price: Decimal::ZERO, value: None }),
                Some(v) => {
                    let v: String = v.chars().take(255).collect();
                    Ok(OptionPrice { label: format!("{} : {}", opt.name, v), price: Decimal::ZERO, value: Some(v) })
                }
            }
        }
    }
}

/// Format monétaire français : 1234.5 -> « 1 234,50 € ».
pub fn fmt_money(d: Decimal, symbol: &str) -> String {
    let d = round2(d);
    let neg = d.is_sign_negative() && !d.is_zero();
    let s = format!("{:.2}", d.abs());
    let (int, frac) = s.split_once('.').unwrap_or((&s, "00"));
    let mut grouped = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            grouped.push('\u{202f}');
        }
        grouped.push(c);
    }
    format!("{}{},{} {}", if neg { "-" } else { "" }, grouped, frac, symbol)
}

/// Devises « zéro décimale » de Stripe : le montant API est exprimé en unités (500 JPY -> 500).
/// Source : https://docs.stripe.com/currencies#zero-decimal
const STRIPE_ZERO_DECIMAL: &[&str] =
    &["BIF", "CLP", "DJF", "GNF", "JPY", "KMF", "KRW", "MGA", "PYG", "RWF", "VND", "VUV", "XAF", "XOF", "XPF"];
/// Devises à trois décimales chez Stripe (montant × 1000, dernier chiffre obligatoirement 0).
const STRIPE_THREE_DECIMAL: &[&str] = &["BHD", "JOD", "KWD", "OMR", "TND"];
/// Cas particuliers Stripe : devises sans fractions mais transmises sur deux décimales (« 00 »).
const STRIPE_WHOLE_TWO_DECIMAL: &[&str] = &["ISK", "UGX"];

/// Nombre de décimales de l'unité mineure Stripe pour `currency` (insensible à la casse).
pub fn stripe_exponent(currency: &str) -> u32 {
    let c = currency.trim().to_ascii_uppercase();
    if STRIPE_ZERO_DECIMAL.contains(&c.as_str()) {
        0
    } else if STRIPE_THREE_DECIMAL.contains(&c.as_str()) {
        3
    } else {
        2
    }
}

/// Montant -> unité mineure Stripe. Pour les devises sans fractions (JPY, ISK, UGX…), le montant
/// est arrondi à l'unité supérieure afin que la facture soit soldée (l'éventuel excédent < 1 unité
/// part en crédit) ; pour les devises à 3 décimales, le montant (déjà à 2 décimales) se termine par 0.
pub fn to_minor(d: Decimal, currency: &str) -> i64 {
    let c = currency.trim().to_ascii_uppercase();
    let exp = stripe_exponent(&c);
    let mut v = round2(d);
    if exp == 0 || STRIPE_WHOLE_TWO_DECIMAL.contains(&c.as_str()) {
        v = v.ceil();
    }
    (v * Decimal::from(10i64.pow(exp))).round().to_i64().unwrap_or(0)
}

/// Unité mineure Stripe -> montant.
pub fn from_minor(m: i64, currency: &str) -> Decimal {
    Decimal::new(m, stripe_exponent(currency))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use serde_json::json;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn opt(kind: &str, choices: Value, unit: Decimal) -> ProductOption {
        ProductOption {
            id: 1,
            product_id: 1,
            name: "RAM".into(),
            key: "memory".into(),
            kind: kind.into(),
            choices,
            unit_price: unit,
            min_value: Some(0),
            max_value: Some(8),
            required: false,
            sort: 0,
        }
    }

    #[test]
    fn rounding() {
        assert_eq!(round2(dec!(1.005)), dec!(1.01));
        assert_eq!(round2(dec!(1.004)), dec!(1.00));
        assert_eq!(round2(dec!(-1.005)), dec!(-1.01));
        assert_eq!(parse_amount("12,5"), Some(dec!(12.50)));
        assert_eq!(parse_amount("1 200,00 €"), Some(dec!(1200.00)));
        assert_eq!(parse_amount("abc"), None);
    }

    #[test]
    fn months_end_of_month() {
        assert_eq!(add_months(d(2026, 1, 31), 1), d(2026, 2, 28));
        assert_eq!(add_months(d(2028, 1, 31), 1), d(2028, 2, 29));
        assert_eq!(add_months(d(2026, 3, 31), 1), d(2026, 4, 30));
        assert_eq!(add_months(d(2026, 11, 15), 3), d(2027, 2, 15));
        assert_eq!(add_months(d(2026, 12, 31), 12), d(2027, 12, 31));
        assert_eq!(add_months(d(2026, 5, 10), 24), d(2028, 5, 10));
        assert_eq!(sub_months(d(2026, 3, 31), 1), d(2026, 2, 28));
        assert_eq!(sub_months(d(2026, 1, 15), 1), d(2025, 12, 15));
        assert_eq!(add_cycle(d(2026, 1, 1), "quarterly"), Some(d(2026, 4, 1)));
        assert_eq!(add_cycle(d(2026, 1, 1), "onetime"), None);
    }

    #[test]
    fn months_anchored_no_drift() {
        // 31/01 -> 28/02 -> 31/03 -> 30/04 -> 31/05 (pas de dérive vers le 28)
        let a = Some(31);
        let mut x = d(2026, 1, 31);
        let mut seq = vec![];
        for _ in 0..4 {
            x = add_months_anchored(x, 1, a);
            seq.push(x);
        }
        assert_eq!(seq, vec![d(2026, 2, 28), d(2026, 3, 31), d(2026, 4, 30), d(2026, 5, 31)]);
        // année bissextile
        assert_eq!(add_months_anchored(d(2028, 1, 31), 1, a), d(2028, 2, 29));
        assert_eq!(add_months_anchored(d(2028, 2, 29), 1, a), d(2028, 3, 31));
        // ancre 30 : 28/02 -> 30/03
        assert_eq!(add_months_anchored(d(2026, 2, 28), 1, Some(30)), d(2026, 3, 30));
        // ancre incohérente (échéance modifiée à la main au 15) : on suit la date
        assert_eq!(add_months_anchored(d(2026, 2, 15), 1, a), d(2026, 3, 15));
        // ancre 28 réelle : reste au 28
        assert_eq!(add_months_anchored(d(2026, 2, 28), 1, Some(28)), d(2026, 3, 28));
        // sans ancre = add_months
        assert_eq!(add_months_anchored(d(2026, 2, 28), 1, None), d(2026, 3, 28));
        assert_eq!(add_months_anchored(d(2026, 11, 30), 3, Some(31)), d(2027, 2, 28));
    }

    #[test]
    fn prorata_calc() {
        // 30 jours de période, 15 restants => moitié
        assert_eq!(prorata(dec!(10), d(2026, 4, 16), d(2026, 4, 1), d(2026, 5, 1)), dec!(5.00));
        assert_eq!(prorata(dec!(10), d(2026, 3, 1), d(2026, 4, 1), d(2026, 5, 1)), dec!(10.00));
        assert_eq!(prorata(dec!(10), d(2026, 6, 1), d(2026, 4, 1), d(2026, 5, 1)), dec!(0.00));
        assert_eq!(prorata(dec!(9.99), d(2026, 4, 11), d(2026, 4, 1), d(2026, 5, 1)), dec!(6.66));
    }

    #[test]
    fn tax_and_coupons() {
        assert_eq!(tax_amount(dec!(10.00), dec!(20)), dec!(2.00));
        assert_eq!(tax_amount(dec!(9.99), dec!(20)), dec!(2.00));
        assert_eq!(tax_amount(dec!(9.99), dec!(5.5)), dec!(0.55));
        assert_eq!(tax_amount(dec!(-5), dec!(20)), dec!(0));
        assert_eq!(coupon_discount("percent", dec!(10), dec!(19.99)), dec!(2.00));
        assert_eq!(coupon_discount("percent", dec!(150), dec!(20)), dec!(20.00));
        assert_eq!(coupon_discount("fixed", dec!(5), dec!(3)), dec!(3));
        assert_eq!(coupon_discount("fixed", dec!(5), dec!(30)), dec!(5));
        assert_eq!(coupon_discount("fixed", dec!(5), dec!(0)), dec!(0));
    }

    #[test]
    fn options_pricing() {
        let sel = opt("select", json!([{"label":"+2 Go","value":"2048","price":"3.00"},{"label":"+4 Go","value":"4096","price":5}]), dec!(0));
        let p = price_option(&sel, Some("2048"), 1).unwrap();
        assert_eq!(p.price, dec!(3.00));
        assert_eq!(p.label, "RAM : +2 Go");
        assert_eq!(price_option(&sel, Some("4096"), 3).unwrap().price, dec!(15.00));
        assert!(price_option(&sel, Some("999"), 1).is_err());
        assert_eq!(price_option(&sel, None, 1).unwrap().price, dec!(0));

        let num = opt("number", json!([]), dec!(1.50));
        assert_eq!(price_option(&num, Some("4"), 1).unwrap().price, dec!(6.00));
        assert_eq!(price_option(&num, Some("4"), 12).unwrap().price, dec!(72.00));
        assert!(price_option(&num, Some("9"), 1).is_err());
        assert!(price_option(&num, Some("x"), 1).is_err());
        assert_eq!(price_option(&num, Some("2"), 0).unwrap().price, dec!(3.00)); // paiement unique

        let cb = opt("checkbox", json!([]), dec!(2));
        assert_eq!(price_option(&cb, Some("on"), 1).unwrap().price, dec!(2.00));
        assert_eq!(price_option(&cb, None, 1).unwrap().price, dec!(0));
        let mut req = cb.clone();
        req.required = true;
        assert!(price_option(&req, None, 1).is_err());
    }

    #[test]
    fn money_format() {
        assert_eq!(fmt_money(dec!(1234.5), "€"), "1\u{202f}234,50 €");
        assert_eq!(fmt_money(dec!(0), "€"), "0,00 €");
        assert_eq!(fmt_money(dec!(-3.2), "€"), "-3,20 €");
        assert_eq!(to_minor(dec!(12.345), "EUR"), 1235);
        assert_eq!(from_minor(1999, "eur"), dec!(19.99));
    }

    #[test]
    fn stripe_minor_units() {
        // zéro décimale
        assert_eq!(to_minor(dec!(500), "jpy"), 500);
        assert_eq!(to_minor(dec!(1000.40), "JPY"), 1001); // arrondi supérieur : la facture est soldée
        assert_eq!(from_minor(500, "jpy"), dec!(500));
        for c in ["KRW", "VND", "CLP", "XAF", "XOF", "XPF", "BIF", "PYG"] {
            assert_eq!(to_minor(dec!(1500), c), 1500, "{c}");
            assert_eq!(from_minor(1500, c), dec!(1500), "{c}");
        }
        // ISK / UGX : sans fractions mais transmises sur deux décimales
        assert_eq!(to_minor(dec!(5), "ISK"), 500);
        assert_eq!(to_minor(dec!(5.20), "UGX"), 600);
        assert_eq!(from_minor(500, "isk"), dec!(5));
        // trois décimales
        assert_eq!(to_minor(dec!(12.345), "KWD"), 12350);
        assert_eq!(to_minor(dec!(1.5), "BHD") % 10, 0);
        assert_eq!(from_minor(12350, "KWD"), dec!(12.35));
        // deux décimales
        assert_eq!(to_minor(dec!(10.99), "usd"), 1099);
        assert_eq!(from_minor(1099, "USD"), dec!(10.99));
    }
}
