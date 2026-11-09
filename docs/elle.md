# Elle consistency checking

## What this proves

Elle is an independent, adversarial consistency checker from Jepsen's toolkit that validates isolation levels by searching *all* dependency cycles in thousands of randomly generated transactions. Unlike Hermitage (which checks known anomaly *instances*), Elle infers anomalies from observations alone across concurrent transaction histories. This means we can falsify claims with production-grade rigor: if Elle reports an unexpected anomaly in our SI history, it is not a test bug — it is a real MVCC bug and becomes a top-priority item.

## Run it

```bash
./scripts/elle_check.sh
```

This fetches the pinned elle-cli jar (supply-chain checksum verified), generates histories via the test suite, runs the verdict matrix, and asserts every expected outcome — including the expected FAILs that prove checker teeth.

**Dev machine setup:** Java 21+ is the only requirement beyond the standard repository toolchain. The script will verify the version and provide a clear error if it is missing or too old.

## Verdict matrix

| History                 | read-committed | snapshot-isolation | serializable |
| ----------------------- | -------------- | ------------------ | ------------ |
| si-storm.json           | (filled by E5)  | (filled by E5)      | (filled by E5) |
| rc-storm.json           | (filled by E5)  | (filled by E5)      | (filled by E5) |
| si-write-skew.json      | (filled by E5)  | (filled by E5)      | (filled by E5) |
| rc-lost-update.json     | (filled by E5)  | (filled by E5)      | (filled by E5) |
