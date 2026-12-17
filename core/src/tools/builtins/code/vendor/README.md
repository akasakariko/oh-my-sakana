# QuickJS for WASI

Unmodified package/quickjs.wasm from
[quickjs-wasi 3.6.2](https://www.npmjs.com/package/quickjs-wasi/v/3.6.2).
This is the same release and tarball integrity as
[Pi's lockfile](https://github.com/earendil-works/pi/blob/01ff087bc6b839e10ddb984d2d59cb1ded8a0245/package-lock.json).
See LICENSE.quickjs-wasi and LICENSE.quickjs-ng. The host uses its core
WebAssembly ABI directly; there is no Node dependency or runtime download.

Verify/reproduce in a scratch directory:

    curl -fSLO https://registry.npmjs.org/quickjs-wasi/-/quickjs-wasi-3.6.2.tgz
    openssl dgst -sha512 -binary quickjs-wasi-3.6.2.tgz | openssl base64 -A
    # FCqGtGOrMgzUiIrMNMA2YnsOxCNwo31dzqXvclXUC6xeT35NJLKXQJsvbeCTjvoFAwZgEAPg8U6+KAPDGXn8Mg==
    tar -xzf quickjs-wasi-3.6.2.tgz package/quickjs.wasm
    shasum -a 256 package/quickjs.wasm
    # d4c9375f2b1ca4dc95f72c8aa2982a7a9951ac8011490d79c6582df732b4bbd9
