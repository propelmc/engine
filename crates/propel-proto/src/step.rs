//! Restore STEP protocol on vsock port 53 — the Gate B wire (spec §4.4), whose target may also be
//! `-`: leave the clock as the snapshot had it.
//!
//! Request (one line): `STEP <target_unix_ns|-> <seedhex|->\n`
//!
//! Response (one line), fields always in this order:
//! `READY rc=<errno> inject=<bytes> inject_err=<errno> rt_before=<ns> rt_after=<ns> mono_before=<ns>
//! mono_after=<ns> boottime=<ns> ur0=<hex16> ur1=<hex16>\n`, or `ERR <reason>\n`.
//!
//! `ur0`/`ur1` are 16 raw bytes of `getrandom` output (32 hex chars) sampled before and after the
//! optional entropy injection.

use std::fmt;

/// Largest seed the guest accepts. Gate B's helper read at most 519 hex chars (259 bytes); the
/// host sends 32 bytes by default.
pub const MAX_SEED_BYTES: usize = 256;
/// Upper bound on a STEP/READY line, newline included. Anything longer is a protocol error.
pub const MAX_LINE_BYTES: usize = 1024;

/// Host → guest: step `CLOCK_REALTIME` to `target_unix_ns` (`None`: leave it alone) and
/// optionally inject `seed` into the kernel entropy pool first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRequest {
    pub target_unix_ns: Option<i64>,
    pub seed: Option<Vec<u8>>,
}

/// Guest → host success reply. Field names and order are the Gate B wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepReady {
    /// errno of `clock_settime` (0 = success).
    pub rc: i32,
    /// Bytes credited via `RNDADDENTROPY` (0 when no seed was sent or injection failed).
    pub inject: u32,
    /// errno of the injection ioctls (0 = success or not attempted).
    pub inject_err: i32,
    pub rt_before: i64,
    pub rt_after: i64,
    pub mono_before: i64,
    pub mono_after: i64,
    pub boottime: i64,
    pub ur0: [u8; 16],
    pub ur1: [u8; 16],
}

/// Guest → host reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepResponse {
    Ready(StepReady),
    Err(String),
}

/// A malformed STEP/READY line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepCodecError(pub String);

impl fmt::Display for StepCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "step codec: {}", self.0)
    }
}

impl std::error::Error for StepCodecError {}

fn err<T>(msg: impl Into<String>) -> Result<T, StepCodecError> {
    Err(StepCodecError(msg.into()))
}

fn strip_line(line: &str) -> Result<&str, StepCodecError> {
    if line.len() > MAX_LINE_BYTES {
        return err(format!("line exceeds {MAX_LINE_BYTES} bytes"));
    }
    let line = line.strip_suffix('\n').unwrap_or(line);
    if line.contains('\n') || line.contains('\r') {
        return err("embedded line break");
    }
    Ok(line)
}

impl StepRequest {
    pub fn encode(&self) -> String {
        let seed = match &self.seed {
            Some(s) => hex::encode(s),
            None => "-".to_owned(),
        };
        match self.target_unix_ns {
            Some(t) => format!("STEP {t} {seed}\n"),
            None => format!("STEP - {seed}\n"),
        }
    }

    /// Strict decode. A missing seed token is accepted and means "no seed", matching the Gate B
    /// helper's `sscanf("STEP %lld %519s")` behaviour; anything else unusual is rejected.
    pub fn decode(line: &str) -> Result<Self, StepCodecError> {
        let line = strip_line(line)?;
        let mut it = line.split(' ');
        if it.next() != Some("STEP") {
            return err("expected STEP");
        }
        let target = it.next().ok_or_else(|| StepCodecError("missing target".into()))?;
        let target_unix_ns = match target {
            "-" => None,
            t => Some(
                t.parse::<i64>()
                    .map_err(|_| StepCodecError(format!("target {t:?} is not an integer")))?,
            ),
        };
        if target_unix_ns.is_some_and(|t| t < 0) {
            return err("target must be non-negative");
        }
        let seed = match it.next() {
            None | Some("-") => None,
            Some(h) => {
                let bytes = hex::decode(h).map_err(|_| StepCodecError(format!("seed {h:?} is not hex")))?;
                if bytes.is_empty() || bytes.len() > MAX_SEED_BYTES {
                    return err(format!("seed must be 1..={MAX_SEED_BYTES} bytes"));
                }
                Some(bytes)
            }
        };
        if it.next().is_some() {
            return err("trailing tokens");
        }
        Ok(Self { target_unix_ns, seed })
    }
}

impl StepResponse {
    pub fn encode(&self) -> String {
        match self {
            StepResponse::Err(reason) => format!("ERR {}\n", reason.replace(['\n', '\r'], " ")),
            StepResponse::Ready(r) => format!(
                "READY rc={} inject={} inject_err={} rt_before={} rt_after={} mono_before={} mono_after={} \
                 boottime={} ur0={} ur1={}\n",
                r.rc,
                r.inject,
                r.inject_err,
                r.rt_before,
                r.rt_after,
                r.mono_before,
                r.mono_after,
                r.boottime,
                hex::encode(r.ur0),
                hex::encode(r.ur1)
            ),
        }
    }

    /// Strict decode: `READY` must carry exactly the ten fields, in wire order.
    pub fn decode(line: &str) -> Result<Self, StepCodecError> {
        let line = strip_line(line)?;
        if let Some(reason) = line.strip_prefix("ERR ") {
            return Ok(StepResponse::Err(reason.to_owned()));
        }
        if line == "ERR" {
            return Ok(StepResponse::Err(String::new()));
        }
        let Some(rest) = line.strip_prefix("READY ") else {
            return err("expected READY or ERR");
        };
        const KEYS: [&str; 10] = [
            "rc",
            "inject",
            "inject_err",
            "rt_before",
            "rt_after",
            "mono_before",
            "mono_after",
            "boottime",
            "ur0",
            "ur1",
        ];
        let toks: Vec<&str> = rest.split(' ').collect();
        if toks.len() != KEYS.len() {
            return err(format!(
                "READY has {} fields, expected {}",
                toks.len(),
                KEYS.len()
            ));
        }
        let mut vals = [""; 10];
        for (i, (tok, key)) in toks.iter().zip(KEYS).enumerate() {
            let Some((k, v)) = tok.split_once('=') else {
                return err(format!("field {tok:?} is not key=value"));
            };
            if k != key {
                return err(format!("field {i} is {k:?}, expected {key:?}"));
            }
            vals[i] = v;
        }
        fn int<T: std::str::FromStr>(k: &str, v: &str) -> Result<T, StepCodecError> {
            v.parse()
                .map_err(|_| StepCodecError(format!("{k}={v:?} is not an integer")))
        }
        fn h16(k: &str, v: &str) -> Result<[u8; 16], StepCodecError> {
            let mut out = [0u8; 16];
            hex::decode_to_slice(v, &mut out)
                .map_err(|_| StepCodecError(format!("{k}={v:?} is not 16 hex bytes")))?;
            Ok(out)
        }
        Ok(StepResponse::Ready(StepReady {
            rc: int("rc", vals[0])?,
            inject: int("inject", vals[1])?,
            inject_err: int("inject_err", vals[2])?,
            rt_before: int("rt_before", vals[3])?,
            rt_after: int("rt_after", vals[4])?,
            mono_before: int("mono_before", vals[5])?,
            mono_after: int("mono_after", vals[6])?,
            boottime: int("boottime", vals[7])?,
            ur0: h16("ur0", vals[8])?,
            ur1: h16("ur1", vals[9])?,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Reconstructed byte-for-byte from the Gate B results (the first row of the 30-day guard run and
    // a clone run): the helper's dprintf format is fixed, so the recorded field values determine
    // the exact wire line. These are the source-of-truth golden replies.
    const REAL_READY_NO_SEED: &str = "READY rc=0 inject=0 inject_err=0 rt_before=1796767992707049058 \
        rt_after=1799362000035227722 mono_before=35251624016 mono_after=35255596974 boottime=35255596974 \
        ur0=9c519868821e9cec9a05d159e0aded54 ur1=001583248e7623da14df3c11cb26c168\n";
    const REAL_READY_SEEDED: &str = "READY rc=0 inject=64 inject_err=0 rt_before=1796767889378670517 \
        rt_after=1796856595158792953 mono_before=35925118392 mono_after=35934959183 boottime=35934959183 \
        ur0=2ea5ae849470d09921e353fadbc2e231 ur1=276be20caae244e1430d7f3abd0f58d4\n";

    #[test]
    fn parses_real_gate_b_ready_reply() {
        let StepResponse::Ready(r) = StepResponse::decode(REAL_READY_NO_SEED).unwrap() else {
            panic!()
        };
        assert_eq!(r.rc, 0);
        assert_eq!(r.inject, 0);
        assert_eq!(r.rt_after, 1_799_362_000_035_227_722);
        assert_eq!(r.mono_after - r.mono_before, 3_972_958);
        assert_eq!(hex::encode(r.ur0), "9c519868821e9cec9a05d159e0aded54");
        // Encoding reproduces the real wire bytes exactly.
        assert_eq!(StepResponse::Ready(r).encode(), REAL_READY_NO_SEED);

        let StepResponse::Ready(s) = StepResponse::decode(REAL_READY_SEEDED).unwrap() else {
            panic!()
        };
        assert_eq!(s.inject, 64);
        assert_eq!(StepResponse::Ready(s).encode(), REAL_READY_SEEDED);
    }

    #[test]
    fn request_round_trips_with_and_without_seed() {
        let none = StepRequest {
            target_unix_ns: Some(1_765_288_931_000_000_000),
            seed: None,
        };
        assert_eq!(none.encode(), "STEP 1765288931000000000 -\n");
        assert_eq!(StepRequest::decode(&none.encode()).unwrap(), none);

        let seeded = StepRequest {
            target_unix_ns: Some(5),
            seed: Some((0u8..32).collect()),
        };
        let line = seeded.encode();
        assert_eq!(
            line,
            format!("STEP 5 {}\n", hex::encode((0u8..32).collect::<Vec<_>>()))
        );
        assert_eq!(StepRequest::decode(&line).unwrap(), seeded);

        let keep = StepRequest {
            target_unix_ns: None,
            seed: Some(vec![0xab]),
        };
        assert_eq!(keep.encode(), "STEP - ab\n");
        assert_eq!(StepRequest::decode(&keep.encode()).unwrap(), keep);
    }

    #[test]
    fn request_matches_gate_b_host_format() {
        // The Gate B host harness formats `STEP {target_ns} {seed_hex or '-'}\n`.
        let r = StepRequest::decode("STEP 1796856595158792953 -\n").unwrap();
        assert_eq!(
            r,
            StepRequest {
                target_unix_ns: Some(1_796_856_595_158_792_953),
                seed: None
            }
        );
        // The C helper's sscanf tolerated a missing seed token.
        assert_eq!(StepRequest::decode("STEP 7").unwrap().seed, None);
        // Max-size seed is accepted.
        let max = format!("STEP 1 {}", "ab".repeat(MAX_SEED_BYTES));
        assert_eq!(
            StepRequest::decode(&max).unwrap().seed.unwrap().len(),
            MAX_SEED_BYTES
        );
    }

    #[test]
    fn request_rejects_malformed_lines() {
        let too_big_seed = format!("STEP 1 {}", "ab".repeat(MAX_SEED_BYTES + 1));
        let too_long = "x".repeat(MAX_LINE_BYTES + 1);
        for bad in [
            "",
            "STEP",
            "STEP\n",
            "step 1 -",
            "STEP x -",
            "STEP -1 -",
            "STEP 1 zz",
            "STEP 1 abc",
            "STEP 1 ",
            "STEP 1 - extra",
            "STEP  1 -",
            "STEP 1 -\r",
            "STEP 1 -\nSTEP 2 -",
            too_big_seed.as_str(),
            too_long.as_str(),
        ] {
            let e = StepRequest::decode(bad).unwrap_err();
            assert!(e.to_string().starts_with("step codec: "), "{bad:?} -> {e}");
        }
    }

    #[test]
    fn response_err_round_trips_and_sanitises() {
        assert_eq!(
            StepResponse::decode("ERR bad request\n").unwrap(),
            StepResponse::Err("bad request".into())
        );
        assert_eq!(
            StepResponse::decode("ERR").unwrap(),
            StepResponse::Err(String::new())
        );
        let e = StepResponse::Err("two\nlines".into());
        assert_eq!(e.encode(), "ERR two lines\n");
        assert_eq!(
            StepResponse::decode(&e.encode()).unwrap(),
            StepResponse::Err("two lines".into())
        );
    }

    #[test]
    fn response_rejects_wrong_field_set_or_order() {
        let swapped = REAL_READY_NO_SEED.replace("rc=0 inject=0", "inject=0 rc=0");
        let missing = REAL_READY_NO_SEED.replace(" boottime=35255596974", "");
        let extra = REAL_READY_NO_SEED.replace('\n', " x=1\n");
        let bad_int = REAL_READY_NO_SEED.replace("rc=0", "rc=zero");
        let bad_hex = REAL_READY_NO_SEED.replace("ur0=9c51", "ur0=zz51");
        let short_hex = REAL_READY_NO_SEED.replace("ur1=001583248e7623da14df3c11cb26c168", "ur1=0015");
        let no_eq = REAL_READY_NO_SEED.replace("rc=0", "rc0");
        for bad in [
            "READY",
            "OK 1",
            "",
            swapped.as_str(),
            missing.as_str(),
            extra.as_str(),
            bad_int.as_str(),
            bad_hex.as_str(),
            short_hex.as_str(),
            no_eq.as_str(),
        ] {
            assert!(StepResponse::decode(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn negative_errno_and_clock_values_round_trip() {
        let r = StepReady {
            rc: 22,
            inject: 0,
            inject_err: 1,
            rt_before: -5,
            rt_after: i64::MAX,
            mono_before: 0,
            mono_after: 1,
            boottime: 2,
            ur0: [0xff; 16],
            ur1: [0; 16],
        };
        let line = StepResponse::Ready(r).encode();
        assert_eq!(StepResponse::decode(&line).unwrap(), StepResponse::Ready(r));
    }
}
