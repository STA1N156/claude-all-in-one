// The real Pi client may fetch only this test's local gateway.
const expected = new URL(process.env.PI_TEST_GATEWAY).origin;
const originalFetch = globalThis.fetch;
globalThis.fetch = (input, options) => {
  const url = new URL(typeof input === 'string' || input instanceof URL ? input : input.url);
  if (url.origin !== expected) throw new Error(`Pi test blocked unexpected fetch: ${url.origin}`);
  return originalFetch(input, { ...options, redirect: 'error' });
};
