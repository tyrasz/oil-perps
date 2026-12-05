// End-of-run staleness check (PRICE_SOURCE=pyth; docs/localnet.md#price-sources):
// run once the pusher is stopped. Waits until the market is in session and
// its pinned feed (the push oracle's account) is older than 60 s, then sends
// an open_position, which perps-core must refuse with StaleOraclePrice:
// nothing else can refresh the account. Exits 0 on that refusal, 1 on any
// other outcome, 2 if the market did not open within STALECHECK_MAX_WAIT_SECS.
import { PublicKey, SystemProgram } from "@solana/web3.js";
import { BN, PRICE_SOURCE, big, connect, loadState, log, namedKey, pdas, programs, send } from "./lib";
import { oracleFresh, readView } from "./view";

const C = "stalecheck";

async function main() {
  if (PRICE_SOURCE !== "pyth") throw new Error("stalecheck is for PRICE_SOURCE=pyth runs");
  const st = loadState();
  const conn = connect();
  const owner = namedKey("house-1");
  const P = programs(conn, owner);
  const market = new PublicKey(st.market);
  const maxWait = Number(process.env.STALECHECK_MAX_WAIT_SECS ?? 900);
  const t0 = Date.now();
  for (;;) {
    const v = await readView(conn, P, st);
    const age = v.t - v.feed.publishTime;
    if (v.open && !oracleFresh(v)) {
      log(C, `chain ${v.t}: in session, feed ${st.feed} published ${age} s ago; sending open_position`);
      const info = await conn.getAccountInfo(market, "confirmed");
      const total = big((P.perps.coder.accounts.decode("market", info!.data) as any).totalPositions);
      const ix = await P.perps.methods
        .openPosition({ side: 0, size: new BN(1_000_000), leverage: 2_000, acceptablePrice: new BN("18446744073709551615") })
        .accounts({
          owner: owner.publicKey, userAccount: pdas.user(owner.publicKey, market), market, position: pdas.position(owner.publicKey, market, total),
          pythPriceFeed: new PublicKey(st.feed), systemProgram: SystemProgram.programId, lpPool: new PublicKey(st.lpPool),
        })
        .instruction();
      const r = await send(conn, C, "open_on_stale_pyth_feed", [ix], [owner]);
      const ok = !r.ok && r.code === "perps_core:StaleOraclePrice";
      log(C, ok ? `refused StaleOraclePrice, as expected (feed ${age} s old)` : `UNEXPECTED: ${r.ok ? "the open succeeded" : r.code}`);
      console.log(JSON.stringify({ stalecheck: ok ? "pass" : "fail", feedAgeSecs: age, code: r.code ?? null, sig: r.sig ?? null }));
      process.exit(ok ? 0 : 1);
    }
    if ((Date.now() - t0) / 1000 > maxWait) {
      log(C, `market not in session with a stale feed within ${maxWait} s (open ${v.open}, feed age ${age} s)`);
      process.exit(2);
    }
    await new Promise((r) => setTimeout(r, 2_000));
  }
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
