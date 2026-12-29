import { bodyHashHex, identityFromSeed } from 'llmtxt/identity';
import { contentSimilarity, minHashFingerprint } from 'llmtxt/similarity';
import { hashContent } from 'llmtxt/hash';

const text = location.pathname;
identityFromSeed(new Uint8Array(32)).then(async identity => {
  document.querySelector('output').value = JSON.stringify({
    publicKey: identity.publicKeyHex,
    digestMatches: hashContent(text) === await bodyHashHex(text),
    score: contentSimilarity(text, 'test entry'),
    fingerprint: minHashFingerprint(text),
  });
});
