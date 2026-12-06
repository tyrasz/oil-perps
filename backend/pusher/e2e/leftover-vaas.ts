// Count accounts owned by the Wormhole receiver other than its bridge config
// and guardian set: encoded VAAs a push left open (their rent not reclaimed).
// Localnet only (e2e/pyth-e2e.sh). Prints the count; exit 1 if any.
import { programPair, list } from '../src/config';
import { Connection } from '@solana/web3.js';

(async () => {
  const pair = programPair(process.env);
  const url = list(process.env.RPC_URLS)[0];
  if (!/^http:\/\/(127\.0\.0\.1|localhost)[:/]/.test(url)) throw new Error(`localnet only: ${url}`);
  const accounts = await new Connection(url, 'confirmed').getProgramAccounts(pair.wormhole, { dataSlice: { offset: 0, length: 0 } });
  // The bridge config (Bridge) and the guardian set are the genesis accounts
  const left = accounts.length - 2;
  console.log(JSON.stringify({ wormholeAccounts: accounts.length, encodedVaasLeft: left }));
  process.exit(left === 0 ? 0 : 1);
})();
