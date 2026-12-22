// Tokens, prices, and what the two make together.
//
// Every report, the TUI and the web app add up the same `Usage`, so a
// token column or a price rule exists in one place.

use std::ops::AddAssign;

/// Token counts by billing column.
///
/// `cache_write_1h` is the part of `cache_write` written at the 1-hour
/// TTL, not an amount on top. Anthropic bills the two TTLs at different
/// multiples of the input rate, so the total alone can't be priced.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_write: u64,
    pub cache_write_1h: u64,
    pub cache_read: u64,
}

impl Tokens {
    pub const fn total(&self) -> u64 {
        self.input + self.output + self.cache_write + self.cache_read
    }

    /// The larger count in each column.
    #[must_use]
    pub fn max(self, other: Self) -> Self {
        Self {
            input: self.input.max(other.input),
            output: self.output.max(other.output),
            cache_write: self.cache_write.max(other.cache_write),
            cache_write_1h: self.cache_write_1h.max(other.cache_write_1h),
            cache_read: self.cache_read.max(other.cache_read),
        }
    }
}

impl AddAssign for Tokens {
    fn add_assign(&mut self, o: Self) {
        self.input += o.input;
        self.output += o.output;
        self.cache_write += o.cache_write;
        self.cache_write_1h += o.cache_write_1h;
        self.cache_read += o.cache_read;
    }
}

/// Dollars by billing column. Both cache TTLs land in `cache_write`: one
/// line on the bill, priced at two rates.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Cost {
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_read: f64,
}

impl Cost {
    pub fn total(&self) -> f64 {
        self.input + self.output + self.cache_write + self.cache_read
    }
}

impl AddAssign for Cost {
    fn add_assign(&mut self, o: Self) {
        self.input += o.input;
        self.output += o.output;
        self.cache_write += o.cache_write;
        self.cache_read += o.cache_read;
    }
}

/// Dollars per million tokens. The default is zero throughout: what a
/// model without a known price is billed at.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Pricing {
    pub input: f64,
    pub output: f64,
    /// 5-minute cache writes.
    pub cache_write: f64,
    /// 1-hour cache writes. Equal to `cache_write` for providers with one
    /// TTL.
    pub cache_write_1h: f64,
    pub cache_read: f64,
}

impl Pricing {
    pub fn cost(&self, t: Tokens) -> Cost {
        // A log claiming more 1-hour writes than writes contradicts
        // itself; clamp so the subtraction can't underflow.
        let long = t.cache_write_1h.min(t.cache_write);
        let short = t.cache_write - long;
        let dollars = |tokens: u64, rate: f64| tokens as f64 * rate / 1_000_000.0;
        Cost {
            input: dollars(t.input, self.input),
            output: dollars(t.output, self.output),
            cache_write: dollars(short, self.cache_write) + dollars(long, self.cache_write_1h),
            cache_read: dollars(t.cache_read, self.cache_read),
        }
    }
}

/// A sum of API calls.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Usage {
    pub tokens: Tokens,
    pub cost: Cost,
    pub calls: u64,
    /// Unix seconds of the latest call, 0 when there are none.
    pub last_ts: i64,
}

impl AddAssign for Usage {
    fn add_assign(&mut self, o: Self) {
        self.tokens += o.tokens;
        self.cost += o.cost;
        self.calls += o.calls;
        self.last_ts = self.last_ts.max(o.last_ts);
    }
}

/// One model's share of a session.
#[derive(Clone, Debug)]
pub struct ModelUsage {
    /// Display name; empty when the log names no model.
    pub model: String,
    pub usage: Usage,
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;

    const OPUS: Pricing = Pricing {
        input: 5.0,
        output: 25.0,
        cache_write: 6.25,
        cache_write_1h: 10.0,
        cache_read: 0.50,
    };

    fn cache_write_cost(p: Pricing, cache_write: u64, cache_write_1h: u64) -> f64 {
        p.cost(Tokens {
            cache_write,
            cache_write_1h,
            ..Tokens::default()
        })
        .cache_write
    }

    #[test]
    fn cache_writes_price_per_ttl() {
        assert_eq!(cache_write_cost(OPUS, 1_000_000, 0), 6.25);
        assert_eq!(cache_write_cost(OPUS, 1_000_000, 1_000_000), 10.0);
        assert_eq!(
            cache_write_cost(OPUS, 1_000_000, 400_000),
            7.75,
            "600k at 6.25/M plus 400k at 10.0/M: the 1h count is part of the total"
        );
    }

    #[test]
    fn a_1h_count_above_the_total_is_clamped() {
        assert_eq!(cache_write_cost(OPUS, 1_000_000, 5_000_000), 10.0);
    }

    #[test]
    fn one_ttl_prices_the_same_however_it_is_split() {
        let p = Pricing {
            cache_write_1h: OPUS.cache_write,
            ..OPUS
        };
        assert_eq!(
            cache_write_cost(p, 800_000, 0),
            cache_write_cost(p, 800_000, 800_000)
        );
    }
}
