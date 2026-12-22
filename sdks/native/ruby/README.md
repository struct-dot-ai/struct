# struct-sdk-native (Ruby)

The native runtime for Struct's Ruby Observations: a CRuby extension over the same Rust capture,
encoding, queue and delivery crates the Python SDK's native package uses. It has no Ruby hooks or
Rails logic of its own; the Ruby SDK (`struct-sdk`) decides what is recorded and drives this
runtime.

`Runtime#routing(version, https, proxy = nil)` uses the `http://` proxy URL selected by Ruby.
Omitting the URL or passing `nil` keeps delivery direct. For HTTPS destinations, the
native sender opens a CONNECT tunnel through the proxy, then asks Ruby to verify the
destination certificate and hostname as it does for direct connections. It does not
support encrypted connections to the proxy itself or SOCKS proxies. Any proxy credentials
travel to the proxy before the encrypted tunnel opens.

Platform gems hold a precompiled extension for Linux (glibc and musl, x86_64 and aarch64) and
macOS (arm64 and x86_64). The generic `ruby` platform gem holds no extension and never compiles;
`StructSDK::Native.extension` then answers `nil`.

```ruby
require "struct_sdk_native"
StructSDK::Native.extension # => StructSDK::Native, or nil when no extension loads
```

Struct code is licensed under the [MIT License](LICENSE). See the
[third-party notices](THIRD_PARTY_NOTICES.txt) for the native extension.
