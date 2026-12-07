import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";
import * as NodeModule from "node:module";
import * as NodeTest from "node:test";

const { SessionMac, verifyDpopSignature } = NodeModule.createRequire(import.meta.url)(
  process.env.T3CODE_TEST_CODEC_PATH ?? "./websocket_ticket_rs.node",
);

NodeTest.test(
  "session signatures interoperate with Node HMAC-SHA256 and reject modified bytes",
  () => {
    const key = Buffer.alloc(32, 0xa3);
    const signer = new SessionMac(key);
    const wrongKey = new SessionMac(Buffer.alloc(32, 0x37));
    for (const payload of [Buffer.alloc(0), Buffer.from("session:水"), Buffer.alloc(8192, 0xff)]) {
      const tag = NodeCrypto.createHmac("sha256", key).update(payload).digest();
      NodeAssert.default.equal(signer.sign(payload), tag.toString("base64url"));
      NodeAssert.default.equal(signer.verify(payload, tag), true);
      NodeAssert.default.equal(wrongKey.verify(payload, tag), false);
      NodeAssert.default.equal(
        signer.verify(Buffer.concat([payload, Buffer.from([0])]), tag),
        false,
      );
      NodeAssert.default.equal(signer.verify(payload, tag.subarray(1)), false);
      tag[0] ^= 1;
      NodeAssert.default.equal(signer.verify(payload, tag), false);
    }
    NodeAssert.default.throws(() => new SessionMac(Buffer.alloc(0)));
  },
);

NodeTest.test(
  "ES256 verifies WebCrypto-compatible compact signatures with either valid S value",
  () => {
    const { privateKey, publicKey } = NodeCrypto.generateKeyPairSync("ec", { namedCurve: "P-256" });
    const jwk = publicKey.export({ format: "jwk" });
    const key = Buffer.concat([
      Buffer.from([4]),
      Buffer.from(jwk.x, "base64url"),
      Buffer.from(jwk.y, "base64url"),
    ]);
    const data = Buffer.from("test-header.test-proof");
    const digest = NodeCrypto.createHash("sha256").update(data).digest();
    const signature = NodeCrypto.sign("sha256", data, {
      key: privateKey,
      dsaEncoding: "ieee-p1363",
    });
    const order = 0xffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551n;
    const otherS = order - BigInt("0x" + signature.subarray(32).toString("hex"));
    const alternate = Buffer.concat([
      signature.subarray(0, 32),
      Buffer.from(otherS.toString(16).padStart(64, "0"), "hex"),
    ]);
    for (const tag of [signature, alternate]) {
      NodeAssert.default.equal(
        verifyDpopSignature(new Uint8Array(tag), new Uint8Array(digest), new Uint8Array(key)),
        true,
      );
      NodeAssert.default.equal(verifyDpopSignature(tag, Buffer.alloc(32), key), false);
    }
    NodeAssert.default.equal(verifyDpopSignature(signature.subarray(1), digest, key), null);
    NodeAssert.default.equal(verifyDpopSignature(signature, digest, Buffer.alloc(65, 4)), null);
  },
);

NodeTest.test(
  "native verification preserves the signed token envelope and legacy encoding fallback",
  () => {
    const signer = new SessionMac(Buffer.from("isolated-test-key"));
    const payload = Buffer.from('{"sid":"test-session"}').toString("base64url");
    const signature = signer.sign(Buffer.from(payload));
    const token = payload + "." + signature;
    for (const input of [token, token + ".ignored"]) {
      NodeAssert.default.deepEqual(signer.openToken(input), { status: "Verified", payload });
    }
    NodeAssert.default.equal(signer.openToken("changed." + signature).status, "InvalidSignature");
    for (const input of ["", ".", "payload", "payload.", ".sig", "payload..sig"]) {
      NodeAssert.default.equal(signer.openToken(input).status, "Malformed");
    }
    for (const tag of [signature + "=", signature + "\r\n", "!", "YWJj"]) {
      NodeAssert.default.equal(signer.openToken(payload + "." + tag).status, "Compatibility");
    }
  },
);
