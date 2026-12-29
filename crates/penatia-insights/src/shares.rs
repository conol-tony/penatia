//! Largest-remainder share distribution in integer tenths (`"58.0"`).

/// Distribute `total_tenths` (usually `1000` for `100.0%`) across `values`
/// (in cents) using the largest-remainder method.
///
/// - `None` or negative values receive `None`.
/// - When `total_tenths <= 0`, or when the overall sum of all non-null values
///   is zero or negative, every entry receives `None`.
/// - Ties on remainder break in favor of the earliest index.
pub fn distribute_shares(values: &[Option<i64>], total_tenths: i64) -> Vec<Option<String>> {
    if total_tenths <= 0 {
        return vec![None; values.len()];
    }
    let overall_sum: i128 = values.iter().flatten().map(|&v| i128::from(v)).sum();
    if overall_sum <= 0 {
        return vec![None; values.len()];
    }
    let positive_sum: i128 = values
        .iter()
        .flatten()
        .filter(|&&v| v > 0)
        .map(|&v| i128::from(v))
        .sum();
    if positive_sum <= 0 {
        return vec![None; values.len()];
    }

    let target = i128::from(total_tenths);
    let mut floors: Vec<Option<i128>> = vec![None; values.len()];
    let mut remainders: Vec<(usize, i128)> = Vec::new();
    let mut floor_sum: i128 = 0;

    for (idx, val) in values.iter().enumerate() {
        match val {
            Some(v) if *v > 0 => {
                let num = i128::from(*v) * target;
                let fl = num / positive_sum;
                let rem = num % positive_sum;
                floors[idx] = Some(fl);
                floor_sum += fl;
                remainders.push((idx, rem));
            }
            Some(0) => {
                floors[idx] = Some(0);
            }
            _ => {
                floors[idx] = None;
            }
        }
    }

    let leftover = (target - floor_sum).max(0) as usize;
    remainders.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    for &(idx, _) in remainders.iter().take(leftover) {
        if let Some(ref mut fl) = floors[idx] {
            *fl += 1;
        }
    }

    floors
        .into_iter()
        .map(|opt| opt.map(format_tenths))
        .collect()
}

/// Same as `distribute_shares` but returns raw integer tenths alongside strings
/// (used by Wealth allocation to sub-distribute each class's tenths among its holdings).
pub fn distribute_tenths_raw(values: &[Option<i64>], total_tenths: i64) -> Vec<Option<i64>> {
    if total_tenths <= 0 {
        return vec![None; values.len()];
    }
    let overall_sum: i128 = values.iter().flatten().map(|&v| i128::from(v)).sum();
    if overall_sum <= 0 {
        return vec![None; values.len()];
    }
    let positive_sum: i128 = values
        .iter()
        .flatten()
        .filter(|&&v| v > 0)
        .map(|&v| i128::from(v))
        .sum();
    if positive_sum <= 0 {
        return vec![None; values.len()];
    }

    let target = i128::from(total_tenths);
    let mut floors: Vec<Option<i128>> = vec![None; values.len()];
    let mut remainders: Vec<(usize, i128)> = Vec::new();
    let mut floor_sum: i128 = 0;

    for (idx, val) in values.iter().enumerate() {
        match val {
            Some(v) if *v > 0 => {
                let num = i128::from(*v) * target;
                let fl = num / positive_sum;
                let rem = num % positive_sum;
                floors[idx] = Some(fl);
                floor_sum += fl;
                remainders.push((idx, rem));
            }
            Some(0) => {
                floors[idx] = Some(0);
            }
            _ => {
                floors[idx] = None;
            }
        }
    }

    let leftover = (target - floor_sum).max(0) as usize;
    remainders.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    for &(idx, _) in remainders.iter().take(leftover) {
        if let Some(ref mut fl) = floors[idx] {
            *fl += 1;
        }
    }

    floors
        .into_iter()
        .map(|opt| opt.map(|v| i64::try_from(v).unwrap_or(0)))
        .collect()
}

pub fn format_tenths(tenths: i128) -> String {
    let whole = tenths / 10;
    let frac = (tenths % 10).abs();
    format!("{whole}.{frac}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wealth_allocation_matches_contract_8_6() {
        // Property 120000.00, Cash 71143.29, CPF 51000.00, Equities 29699.90, Crypto 26336.36
        let vals = [
            Some(12_000_000),
            Some(7_114_329),
            Some(5_100_000),
            Some(2_969_990),
            Some(2_633_636),
        ];
        let out = distribute_shares(&vals, 1000);
        let strs: Vec<&str> = out.iter().map(|o| o.as_deref().unwrap()).collect();
        assert_eq!(strs, ["40.2", "23.9", "17.1", "10.0", "8.8"]);
    }

    #[test]
    fn non_positive_total_gives_all_none() {
        assert_eq!(
            distribute_shares(&[Some(0), Some(0)], 1000),
            vec![None, None]
        );
        assert_eq!(
            distribute_shares(&[Some(200), Some(-500)], 1000),
            vec![None, None]
        );
    }

    #[test]
    fn null_entries_stay_none() {
        let out = distribute_shares(&[Some(100), None, Some(100)], 1000);
        assert_eq!(
            out,
            vec![Some("50.0".to_owned()), None, Some("50.0".to_owned())]
        );
    }
}
