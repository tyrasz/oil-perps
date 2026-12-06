// Pyth accumulator updates as Hermes serves them (TEST ONLY: localnet's mock
// Hermes). Byte formats from pythnet-sdk (pyth-crosschain
// pythnet/pythnet_sdk: wire/v1, accumulators/merkle, messages) and the
// Wormhole v1 VAA:
//
//   AccumulatorUpdateData  "PNAU" | major 1 | minor 0 | trailing header len 0
//                          | update type 0 (WormholeMerkle) | u16 vaa len | vaa
//                          | u8 n | n × (u16 msg len | msg | u8 proof len | 20-byte nodes)
//   VAA                    version 1 | u32 guardian set index | u8 n sigs
//                          | n × (u8 guardian index | r 32 | s 32 | v 1) | body
//   body                   u32 timestamp | u32 nonce | u16 emitter chain
//                          | 32 emitter address | u64 sequence | u8 consistency | payload
//   payload                "AUWV" | 0 (merkle root) | u64 slot | u32 ring size | 20-byte root
//   PriceFeedMessage       0 | feed id 32 | i64 price | u64 conf | i32 expo
//                          | i64 publish time | i64 prev publish time | i64 ema | u64 ema conf
//
// All integers big-endian. Guardians sign keccak256(keccak256(body)). The
// Merkle tree is keccak256 truncated to 20 bytes: leaf = H(0 | msg), node =
// H(1 | min(l, r) | max(l, r)), padding = H(2), leaves padded to a power of 2.
// The self-test checks the decoder, the digest and the Merkle check against
// a real mainnet update (e2e/hermes-xau-update.json).
import { secp256k1 } from '@noble/curves/secp256k1';
import { keccak_256 } from '@noble/hashes/sha3';

export const PYTHNET_CHAIN = 26;
/** Pythnet's accumulator emitter, the data source the mainnet Receiver configs accept. */
export const PYTHNET_EMITTER = Buffer.from('PythnetPythnetPythnetPythnetPyth', 'ascii');

export interface PriceFeedMessage {
  feedId: Buffer;
  price: bigint;
  conf: bigint;
  exponent: number;
  publishTime: number;
  prevPublishTime: number;
  emaPrice: bigint;
  emaConf: bigint;
}

const k160 = (...parts: Uint8Array[]): Buffer => Buffer.from(keccak_256(Buffer.concat(parts))).subarray(0, 20);
export const hashLeaf = (msg: Uint8Array) => k160(Buffer.from([0]), msg);
export const hashNull = () => k160(Buffer.from([2]));
export function hashNode(l: Buffer, r: Buffer): Buffer {
  return Buffer.compare(l, r) <= 0 ? k160(Buffer.from([1]), l, r) : k160(Buffer.from([1]), r, l);
}

export function encodePriceFeedMessage(m: PriceFeedMessage): Buffer {
  const b = Buffer.alloc(85);
  b.writeUInt8(0, 0);
  m.feedId.copy(b, 1);
  b.writeBigInt64BE(m.price, 33);
  b.writeBigUInt64BE(m.conf, 41);
  b.writeInt32BE(m.exponent, 49);
  b.writeBigInt64BE(BigInt(m.publishTime), 53);
  b.writeBigInt64BE(BigInt(m.prevPublishTime), 61);
  b.writeBigInt64BE(m.emaPrice, 69);
  b.writeBigUInt64BE(m.emaConf, 77);
  return b;
}

export function decodePriceFeedMessage(b: Buffer): PriceFeedMessage {
  if (b.length < 85 || b[0] !== 0) throw new Error('not a PriceFeedMessage');
  return {
    feedId: Buffer.from(b.subarray(1, 33)),
    price: b.readBigInt64BE(33),
    conf: b.readBigUInt64BE(41),
    exponent: b.readInt32BE(49),
    publishTime: Number(b.readBigInt64BE(53)),
    prevPublishTime: Number(b.readBigInt64BE(61)),
    emaPrice: b.readBigInt64BE(69),
    emaConf: b.readBigUInt64BE(77),
  };
}

/** The tree over `leaves` (pythnet-sdk MerkleTree::new): its root and each leaf's proof. */
export function merkleTree(leaves: Buffer[]): { root: Buffer; proofs: Buffer[][] } {
  if (!leaves.length) throw new Error('empty tree');
  let depth = 0;
  while (1 << depth < leaves.length) depth++;
  const tree: Buffer[] = new Array(1 << (depth + 1));
  for (let i = 0; i < 1 << depth; i++) tree[(1 << depth) + i] = i < leaves.length ? hashLeaf(leaves[i]) : hashNull();
  for (let id = (1 << depth) - 1; id >= 1; id--) tree[id] = hashNode(tree[2 * id], tree[2 * id + 1]);
  const proofs = leaves.map((_, i) => {
    const path: Buffer[] = [];
    for (let idx = (1 << depth) + i; idx > 1; idx >>= 1) path.push(tree[idx ^ 1]);
    return path;
  });
  return { root: tree[1], proofs };
}

export function merkleCheck(root: Buffer, proof: Buffer[], msg: Buffer): boolean {
  let cur = hashLeaf(msg);
  for (const p of proof) cur = hashNode(cur, p);
  return cur.equals(root);
}

export interface VaaBody {
  timestamp: number;
  nonce: number;
  emitterChain: number;
  emitterAddress: Buffer;
  sequence: bigint;
  consistencyLevel: number;
  payload: Buffer;
}

export function encodeBody(b: VaaBody): Buffer {
  const h = Buffer.alloc(51);
  h.writeUInt32BE(b.timestamp, 0);
  h.writeUInt32BE(b.nonce, 4);
  h.writeUInt16BE(b.emitterChain, 8);
  b.emitterAddress.copy(h, 10);
  h.writeBigUInt64BE(b.sequence, 42);
  h.writeUInt8(b.consistencyLevel, 50);
  return Buffer.concat([h, b.payload]);
}

/** What guardians sign: keccak256(keccak256(body)). */
export const vaaDigest = (body: Buffer) => Buffer.from(keccak_256(keccak_256(body)));

/** A guardian's Ethereum-style address: the last 20 bytes of keccak256(uncompressed pubkey without its 0x04). */
export function guardianAddress(secret: Uint8Array): Buffer {
  const pub = secp256k1.getPublicKey(secret, false).subarray(1);
  return Buffer.from(keccak_256(pub)).subarray(12);
}

export interface Guardian {
  index: number;
  secret: Uint8Array;
}

export function signVaa(guardianSetIndex: number, signers: Guardian[], body: Buffer): Buffer {
  const digest = vaaDigest(body);
  const sorted = [...signers].sort((a, b) => a.index - b.index);
  const head = Buffer.alloc(6);
  head.writeUInt8(1, 0);
  head.writeUInt32BE(guardianSetIndex, 1);
  head.writeUInt8(sorted.length, 5);
  const sigs = sorted.map((g) => {
    const s = secp256k1.sign(digest, g.secret, { lowS: true });
    const out = Buffer.alloc(66);
    out.writeUInt8(g.index, 0);
    Buffer.from(s.toCompactRawBytes()).copy(out, 1);
    out.writeUInt8(s.recovery!, 65);
    return out;
  });
  return Buffer.concat([head, ...sigs, body]);
}

export interface ParsedVaa {
  guardianSetIndex: number;
  signatures: { index: number; rs: Buffer; v: number }[];
  body: Buffer;
  emitterChain: number;
  emitterAddress: Buffer;
  payload: Buffer;
}

export function parseVaa(v: Buffer): ParsedVaa {
  if (v[0] !== 1) throw new Error(`VAA version ${v[0]}`);
  const n = v[5];
  const signatures = [];
  for (let i = 0; i < n; i++) {
    const o = 6 + 66 * i;
    signatures.push({ index: v[o], rs: Buffer.from(v.subarray(o + 1, o + 65)), v: v[o + 65] });
  }
  const body = Buffer.from(v.subarray(6 + 66 * n));
  return {
    guardianSetIndex: v.readUInt32BE(1),
    signatures,
    body,
    emitterChain: body.readUInt16BE(8),
    emitterAddress: Buffer.from(body.subarray(10, 42)),
    payload: Buffer.from(body.subarray(51)),
  };
}

/** The guardian address that produced `sig` over `body`. */
export function recoverGuardian(body: Buffer, sig: { rs: Buffer; v: number }): Buffer {
  const s = secp256k1.Signature.fromCompact(sig.rs).addRecoveryBit(sig.v);
  const pub = s.recoverPublicKey(vaaDigest(body)).toRawBytes(false).subarray(1);
  return Buffer.from(keccak_256(pub)).subarray(12);
}

export function merkleRootPayload(slot: bigint, ringSize: number, root: Buffer): Buffer {
  const b = Buffer.alloc(37);
  b.write('AUWV', 0, 'ascii');
  b.writeUInt8(0, 4);
  b.writeBigUInt64BE(slot, 5);
  b.writeUInt32BE(ringSize, 13);
  root.copy(b, 17);
  return b;
}

export function parseMerkleRootPayload(p: Buffer): { slot: bigint; ringSize: number; root: Buffer } {
  if (p.subarray(0, 4).toString('ascii') !== 'AUWV' || p[4] !== 0) throw new Error('not a merkle-root payload');
  return { slot: p.readBigUInt64BE(5), ringSize: p.readUInt32BE(13), root: Buffer.from(p.subarray(17, 37)) };
}

export interface MerkleUpdate {
  message: Buffer;
  proof: Buffer[];
}

export function encodeAccumulatorUpdate(vaa: Buffer, updates: MerkleUpdate[]): Buffer {
  const parts: Buffer[] = [Buffer.from('PNAU', 'ascii'), Buffer.from([1, 0, 0, 0])];
  const vl = Buffer.alloc(2);
  vl.writeUInt16BE(vaa.length);
  parts.push(vl, vaa, Buffer.from([updates.length]));
  for (const u of updates) {
    const ml = Buffer.alloc(2);
    ml.writeUInt16BE(u.message.length);
    parts.push(ml, u.message, Buffer.from([u.proof.length]), ...u.proof);
  }
  return Buffer.concat(parts);
}

export function decodeAccumulatorUpdate(b: Buffer): { vaa: Buffer; updates: MerkleUpdate[] } {
  if (b.subarray(0, 4).toString('ascii') !== 'PNAU' || b[4] !== 1) throw new Error('not a v1 accumulator update');
  let o = 7 + b[6];
  if (b[o++] !== 0) throw new Error('not a WormholeMerkle update');
  const vl = b.readUInt16BE(o);
  o += 2;
  const vaa = Buffer.from(b.subarray(o, o + vl));
  o += vl;
  const n = b[o++];
  const updates: MerkleUpdate[] = [];
  for (let i = 0; i < n; i++) {
    const ml = b.readUInt16BE(o);
    o += 2;
    const message = Buffer.from(b.subarray(o, o + ml));
    o += ml;
    const np = b[o++];
    const proof: Buffer[] = [];
    for (let j = 0; j < np; j++, o += 20) proof.push(Buffer.from(b.subarray(o, o + 20)));
    updates.push({ message, proof });
  }
  if (o !== b.length) throw new Error(`${b.length - o} trailing bytes`);
  return { vaa, updates };
}

/**
 * One accumulator "slot" as Pythnet would publish it: a Merkle tree over
 * `messages`, its root signed by `signers` of guardian set `guardianSetIndex`
 * under Pythnet's emitter. Returns the signed VAA and each message's proof.
 * `treeSize` pads the tree with filler leaves, so proofs have mainnet's
 * depth (Pythnet's tree holds thousands of feeds: 12-node proofs, 2026-11).
 */
export function buildSlot(
  messages: PriceFeedMessage[],
  slot: bigint,
  guardianSetIndex: number,
  signers: Guardian[],
  sequence: bigint,
  treeSize = 0
): { vaa: Buffer; updates: MerkleUpdate[] } {
  const encoded = messages.map(encodePriceFeedMessage);
  const filler: Buffer[] = [];
  for (let i = encoded.length; i < treeSize; i++) {
    const f = Buffer.alloc(85);
    f.writeUInt8(0xff, 0);
    f.writeBigUInt64BE(slot, 1);
    f.writeUInt32BE(i, 9);
    filler.push(f);
  }
  const tree = merkleTree([...encoded, ...filler]);
  const root = tree.root;
  const proofs = tree.proofs.slice(0, encoded.length);
  const body = encodeBody({
    timestamp: Math.max(0, ...messages.map((m) => m.publishTime)),
    nonce: 0,
    emitterChain: PYTHNET_CHAIN,
    emitterAddress: PYTHNET_EMITTER,
    sequence,
    consistencyLevel: 1,
    payload: merkleRootPayload(slot, 0, root),
  });
  const vaa = signVaa(guardianSetIndex, signers, body);
  return { vaa, updates: encoded.map((message, i) => ({ message, proof: proofs[i] })) };
}
