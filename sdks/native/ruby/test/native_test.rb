# frozen_string_literal: true

# The extension against what Struct would store: each test records through a real runtime, Rust
# delivery posts the batch to a local receiver, and the shared decoder (`decode_batch`, built
# only with the `test-surface` feature) rebuilds the OTLP records the consumer writes.
#
#   bundle exec rake test

require "digest"
require "json"
require "minitest/autorun"
require "openssl"
require "socket"
require "timeout"
require "tmpdir"
require "weakref"
require "struct_sdk_native"

# Collects what `Warning.warn` is given on a thread that asks, and passes the rest on.
module CollectedWarnings
  def warn(message, **kwargs)
    (collected = Thread.current[:collected_warnings]) ? collected << message : super
  end
end
Warning.singleton_class.prepend(CollectedWarnings)

class StructSDKNativeTest < Minitest::Test
  DEFINITION = "def_#{'1' * 32}"
  OUTPUT = "out_#{'2' * 32}"

  class Receiver
    attr_reader :url

    def initialize(status = 202)
      @server = TCPServer.new("127.0.0.1", 0)
      @url = "http://127.0.0.1:#{@server.addr[1]}/v1/observations/batches"
      @bodies = Queue.new
      @thread = Thread.new do
        loop do
          client = @server.accept
          head = +""
          head << client.readpartial(1) until head.end_with?("\r\n\r\n")
          if head.start_with?("POST ")
            length = head[/content-length: *(\d+)/i, 1].to_i
            body = +"".b
            body << client.readpartial(length - body.bytesize) while body.bytesize < length
            @bodies << [head, body]
            client.write("HTTP/1.1 #{status} OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
          else
            client.write("HTTP/1.1 405 No\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
          end
          client.close
        rescue IOError, SystemCallError
          nil
        end
      end
    end

    def next_body(seconds = 10)
      Timeout.timeout(seconds) { @bodies.pop }
    end

    def empty?
      @bodies.empty?
    end

    def close
      @thread.kill
      @server.close
    end
  end

  def setup
    @native = StructSDK::Native.extension
    assert @native, "the compiled extension did not load"
    @receiver = Receiver.new
    @runtime = runtime(@receiver.url)
  end

  def teardown
    return unless @runtime

    @runtime.close(0.5)
    @runtime.finish
    @receiver.close
  end

  def runtime(url)
    runtime = @native::Runtime.create(
      [["service.name", "native-test"], ["deployment.environment.name", "test"], ["process.pid", Process.pid]],
      url, [["X-Struct-Ingest-Key", "sk-test"]], {"delay" => 0.05},
    )
    assert runtime
    assert runtime.routing(1, false)
    assert_equal 2, runtime.start
    runtime
  end

  def encoding(fields, name)
    definition = {"definition_id" => DEFINITION, "event_name" => name, "fields" => fields, "kind" => "event",
                  "output_id" => OUTPUT, "severity" => "INFO", "static" => [], "version" => 1}
    JSON.generate(definition)
  end

  def plan(kind, type, root, field: "quote.units", runtime: @runtime)
    json = encoding([{"name" => field, "type" => type}], "quote.#{kind}")
    @encodings = (@encodings || []) << json
    runtime.register({
      "kind" => kind, "encoding" => json, "encoding_id" => Digest::SHA256.hexdigest(json),
      "definition_id" => DEFINITION, "output_id" => OUTPUT, "observation" => "obs_test",
      "event_name" => "quote.#{kind}", "severity" => "INFO", "attributes" => [[field, "captured"]],
      "reads" => [["captured", type, root]], "function" => "Acme::Checkout#quote",
      "file" => "app/services/acme/checkout.rb", "line" => 3,
    })
  end

  def stored
    head, body = @receiver.next_body
    assert_match(/content-encoding: *gzip/i, head)
    assert_match(/user-agent: *struct-sdk-ruby-native/i, head)
    assert_match(/x-struct-ingest-key: *sk-test/i, head)
    @native.decode_batch(body, @encodings.uniq)
  end

  def states(attributes)
    JSON.parse(attributes.fetch("struct.capture.field_states", "{}"))
  end

  def test_an_integer_return_is_stored_with_its_code_location
    returned = plan("return", "int", "result")
    assert @runtime.record(returned, nil, 4, 41)
    events = stored
    assert_equal 1, events.size
    name, attributes = events.first
    assert_equal "quote.return", name
    assert_equal 41, attributes["quote.units"]
    assert_equal "Acme::Checkout#quote", attributes["code.function.name"]
    assert_equal "app/services/acme/checkout.rb", attributes["code.file.path"]
    assert_equal 3, attributes["code.line.number"]
  end

  def test_read_outcomes_match_the_ruby_sender
    returned = plan("return", "int", "result")
    values = [nil, 2**70, -(2**63), 2**63, "41", 1.5, true, {"a" => 1}, Object.new, [1]]
    values.each { |value| assert @runtime.record(returned, nil, 1, value) }
    events = []
    events.concat(stored) while events.size < values.size
    by_order = events.map { |_, attributes| [attributes["quote.units"], states(attributes)["quote.units"]] }
    assert_equal [
      [nil, "null"], [nil, "limit_exceeded"], [-(2**63), nil], [nil, "limit_exceeded"],
      [nil, "type_mismatch"], [nil, "type_mismatch"], [nil, "type_mismatch"], [nil, "type_mismatch"],
      [nil, "type_mismatch"], [nil, "type_mismatch"],
    ], by_order
  end

  def test_start_arguments_read_by_position
    started = plan("start", "bool", 1)
    assert @runtime.record(started, nil, 1, [5, true])
    assert @runtime.record(started, nil, 1, [5, 1])
    assert @runtime.record(started, nil, 1, [5])
    events = []
    events.concat(stored) while events.size < 3
    assert_equal [[true, nil], [nil, "type_mismatch"], [nil, "missing"]],
      events.map { |_, attributes| [attributes["quote.units"], states(attributes)["quote.units"]] }
    refute @runtime.record(started, nil, 1, 5), "a start needs its argument Array"
  end

  def test_a_captured_value_keeps_its_original_timestamp_in_delivery
    returned = plan("return", "int", "result")
    timestamp_ns = 1_731_234_567_890_123_456
    assert @runtime.record_captured(returned, nil, 1, 71, timestamp_ns)
    _, body = @receiver.next_body
    assert_equal [timestamp_ns], @native.decode_timestamps(body, @encodings)
  end

  def test_snapshot_encodes_a_flattened_collection_count_at_its_slot
    assert_nil plan("snapshot", "int", "result")
    snapshot = plan("snapshot", "int", 1)
    assert_equal "snapshot", snapshot.kind
    refute @runtime.record_captured(snapshot, nil, 1, 71, 1_731_234_567_890_123_456)
    assert @runtime.record_captured(snapshot, nil, 1, [Object.new, 2], 1_731_234_567_890_123_456)
    assert_equal [2], stored.map { |_, attributes| attributes["quote.units"] }
  end

  def test_an_escaping_error_event_is_not_supported
    assert_nil plan("error", "string", "exception", field: "error.type")
  end

  def test_a_plan_registers_only_for_its_own_kind_and_runtime
    assert_nil plan("return", "int", 0)
    assert_nil plan("start", "int", "result")
    assert_nil plan("error", "int", "exception", field: "error.type")
    other = @native::Runtime.create([["service.name", "other"]], @receiver.url, [], {})
    foreign = plan("return", "int", "result", runtime: other)
    refute @runtime.record(foreign, nil, 1, 1)
    other.close(0)
    other.finish
  end

  def test_a_forked_child_records_nothing_through_its_parents_runtime
    returned = plan("return", "int", "result")
    reader, writer = IO.pipe
    pid = fork do
      reader.close
      writer.write(@runtime.record(returned, nil, 1, 1) ? "recorded" : "refused")
      writer.write(@runtime.stats.empty? ? " silent" : " counted")
      writer.close
      exit!(0)
    end
    writer.close
    Process.wait(pid)
    assert_equal "refused silent", reader.read
    assert @runtime.record(returned, nil, 1, 2)
    assert_equal [2], stored.map { |_, attributes| attributes["quote.units"] }
  end

  def test_stats_and_delivery_status_report_what_happened
    returned = plan("return", "int", "result")
    assert @runtime.record(returned, nil, 1, 1)
    stored
    deadline = Process.clock_gettime(Process::CLOCK_MONOTONIC) + 5
    sleep 0.01 until @runtime.delivery_status["ok_age"] || Process.clock_gettime(Process::CLOCK_MONOTONIC) > deadline
    assert_equal 1, @runtime.stats["admitted"]
    assert_equal 1, @runtime.stats["delivery.accepted"]
    status = @runtime.delivery_status
    assert status["ok_age"]
    assert_equal({}, status["refused"])
  end

  def test_close_sends_what_is_queued_before_finish_returns
    slow = Receiver.new
    runtime = @native::Runtime.create([["service.name", "native-test"]], slow.url, [], {"delay" => 30.0})
    runtime.routing(1, false)
    runtime.start
    returned = plan("return", "int", "result", runtime: runtime)
    3.times { |value| runtime.record(returned, nil, 1, value) }
    runtime.close(5.0)
    assert runtime.finish
    _, body = slow.next_body(1)
    assert_equal [0, 1, 2], @native.decode_batch(body, @encodings).map { |_, attributes| attributes["quote.units"] }
    slow.close
  end

  def counted(runtime, cause)
    runtime.stats.sum { |key, value| key == cause || key.end_with?(".#{cause}") ? value : 0 }
  end

  def test_limits_take_symbol_or_string_keys
    [{max_records: 1, delay: 30.0}, {"max_records" => 1, "delay" => 30.0}].each do |limits|
      runtime = @native::Runtime.create([["service.name", "native-test"]], @receiver.url, [], limits)
      returned = plan("return", "int", "result", runtime: runtime)
      3.times { |value| assert runtime.record(returned, nil, 1, value) }
      assert_equal [1, 2], runtime.stats.values_at("admitted", "queue_full"), limits.inspect
      runtime.close(0)
      runtime.finish
    end
    runtime = @native::Runtime.create([["service.name", "native-test"]], @receiver.url, [], {max_bytes: 1})
    assert runtime.record(plan("return", "int", "result", runtime: runtime), nil, 1, 1)
    assert_equal [0, 1], runtime.stats.values_at("admitted", "queue_bytes_full")
    runtime.close(0)
    runtime.finish
  end

  def test_finish_drops_and_counts_what_was_never_sent
    unstarted = @native::Runtime.create([["service.name", "native-test"]], @receiver.url, [], {})
    returned = plan("return", "int", "result", runtime: unstarted)
    3.times { |value| unstarted.record(returned, nil, 1, value) }
    unstarted.close(0)
    assert unstarted.finish
    assert_equal [3, 0, 0], unstarted.stats.values_at("shutdown_abandoned", "outstanding_records", "queued_records")

    blocked = TCPServer.new("127.0.0.1", 0)
    started = @native::Runtime.create([["service.name", "native-test"]],
      "http://127.0.0.1:#{blocked.addr[1]}/v1/observations/batches", [], {delay: 30.0})
    started.routing(1, false)
    started.start
    returned = plan("return", "int", "result", runtime: started)
    3.times { |value| started.record(returned, nil, 1, value) }
    started.close(0)
    started.finish
    stats = started.stats
    assert_equal [0, 0], stats.values_at("outstanding_records", "queued_records")
    assert_equal 3, counted(started, "shutdown_abandoned") + stats.fetch("delivery.accepted", 0)
    blocked.close
  end

  def test_floats_keep_finite_values_and_refuse_the_rest
    floats = plan("return", "float", "result")
    values = [1.5, -0.25, 1e300, Float::NAN, Float::INFINITY, -Float::INFINITY]
    values.each { |value| assert @runtime.record(floats, nil, 1, value) }
    events = []
    events.concat(stored) while events.size < values.size
    assert_equal [[1.5, nil], [-0.25, nil], [1e300, nil], [nil, "type_mismatch"], [nil, "type_mismatch"],
                  [nil, "type_mismatch"]],
      events.map { |_, attributes| [attributes["quote.units"], states(attributes)["quote.units"]] }
  end

  def test_strings_read_utf8_forms_and_call_no_method
    tracked = Class.new(String) do
      attr_reader :calls

      %i[to_s to_str encoding bytes force_encoding valid_encoding? b inspect ==].each do |name|
        define_method(name) do |*args|
          @calls = (@calls || 0) + 1
          super(*args)
        end
      end
    end
    subclass = tracked.new("abc")
    strings = plan("return", "string", "result")
    values = [
      String.new("héllo"), String.new("abc", encoding: Encoding::US_ASCII), String.new("abc", encoding: Encoding::BINARY),
      String.new("ok\xFF"), String.new("\xC3\xA9", encoding: Encoding::BINARY),
      "é".encode(Encoding::UTF_16LE), String.new("ok\xC3\xA9", encoding: Encoding::US_ASCII), subclass
    ]
    values.each { |value| assert @runtime.record(strings, nil, 1, value) }
    events = []
    events.concat(stored) while events.size < values.size
    assert_equal [["héllo", nil], ["abc", nil], ["abc", nil], [nil, "invalid_string"], [nil, "invalid_string"],
                  [nil, "invalid_string"], [nil, "invalid_string"], [nil, "type_mismatch"]],
      events.map { |_, attributes| [attributes["quote.units"], states(attributes)["quote.units"]] }
    assert_nil subclass.calls
  end

  def test_a_long_string_keeps_a_bounded_prefix_of_whole_characters
    strings = plan("return", "string", "result")
    values = [
      "a" * 5000,
      "#{'a' * 4095}é",
      String.new("#{'a' * 4096}\xFF"),
      String.new("#{'a' * 4096}\xFF", encoding: Encoding::BINARY),
      String.new("\xFF#{'a' * 5000}"),
      String.new("#{'a' * 4096}\xC3\xA9", encoding: Encoding::US_ASCII),
    ]
    values.each { |value| assert @runtime.record(strings, nil, 1, value) }
    events = []
    events.concat(stored) while events.size < values.size
    assert_equal [["a" * 4096, "truncated"], ["a" * 4095, "truncated"], ["a" * 4096, "truncated"],
                  ["a" * 4096, "truncated"], [nil, "invalid_string"], ["a" * 4096, "truncated"]],
      events.map { |_, attributes| [attributes["quote.units"], states(attributes)["quote.units"]] }
  end

  def test_tick_gives_back_burst_headroom
    runtime = @native::Runtime.create([["service.name", "native-test"]], @receiver.url, [],
      {max_records: 100_000, max_bytes: 1 << 30, delay: 0.01})
    runtime.routing(1, false)
    strings = plan("return", "string", "result", runtime: runtime)
    text = "x" * 4000
    # The burst queues before any sender starts, each record waiting for the ring keeper to provision
    # room, so the ring holds all of it at once however the threads are scheduled.
    3000.times do |count|
      200.times do
        runtime.record(strings, nil, 1, text)
        break if runtime.stats["admitted"] > count
        sleep 0.005
      end
    end
    assert_equal 3000, runtime.stats["admitted"], runtime.stats.inspect
    runtime.start
    deadline = Process.clock_gettime(Process::CLOCK_MONOTONIC) + 20
    until runtime.stats["outstanding_records"].zero? || Process.clock_gettime(Process::CLOCK_MONOTONIC) > deadline
      sleep 0.05
    end
    sleep 1.5
    before = runtime.stats
    assert_operator before["ring_spare_bytes"], :>, (1 << 20) + (256 << 10), before.inspect
    runtime.tick
    after = runtime.stats
    assert_operator after["ring_spare_bytes"], :<=, (1 << 20) + (256 << 10), after.inspect
    assert_equal before["ring_retired"] + 1, after["ring_retired"]
    runtime.close(0)
    runtime.finish
  end

  # Answers every POST on a connection it keeps open, as a real ingest does, and counts the
  # connections still open.
  class KeepAliveReceiver
    attr_reader :url

    def initialize
      @server = TCPServer.new("127.0.0.1", 0)
      @url = "http://127.0.0.1:#{@server.addr[1]}/v1/observations/batches"
      @open = 0
      @posts = 0
      @lock = Mutex.new
      @thread = Thread.new do
        loop { serve(@server.accept) }
      rescue IOError, SystemCallError
        nil
      end
    end

    def serve(client)
      @lock.synchronize { @open += 1 }
      Thread.new do
        loop do
          head = +""
          head << client.readpartial(1) until head.end_with?("\r\n\r\n")
          length = head[/content-length: *(\d+)/i, 1].to_i
          client.read(length) if length.positive?
          @lock.synchronize { @posts += 1 } if head.start_with?("POST ")
          status = head.start_with?("POST ") ? "202 Accepted" : "405 No"
          client.write("HTTP/1.1 #{status}\r\ncontent-length: 0\r\n\r\n")
        end
      rescue IOError, SystemCallError
        nil
      ensure
        client.close
        @lock.synchronize { @open -= 1 }
      end
    end

    def open = @lock.synchronize { @open }
    def posts = @lock.synchronize { @posts }

    def close
      @thread.kill
      @server.close
    end
  end

  def test_finished_runtimes_let_go_of_their_connections
    receiver = KeepAliveReceiver.new
    kept = Array.new(80) do |index|
      runtime = @native::Runtime.create([["service.name", "native-test"]], receiver.url, [], {delay: 0.0})
      runtime.routing(1, false)
      runtime.start
      runtime.record(plan("return", "int", "result", runtime: runtime), nil, 1, index)
      runtime.close(5.0)
      assert runtime.finish, "runtime #{index}"
      runtime
    end
    deadline = Process.clock_gettime(Process::CLOCK_MONOTONIC) + 5
    sleep 0.05 until receiver.open.zero? || Process.clock_gettime(Process::CLOCK_MONOTONIC) > deadline
    assert_equal 80, receiver.posts
    assert_equal 80, kept.sum { |runtime| runtime.stats.fetch("delivery.accepted", 0) }
    assert_equal 0, receiver.open
    receiver.close
  end

  def test_create_refuses_without_the_fork_guard
    @native._set_fork_guarded(false)
    assert_nil @native::Runtime.create([["service.name", "native-test"]], @receiver.url, [], {})
  ensure
    @native._set_fork_guarded(true)
    assert @native::Runtime.create([["service.name", "native-test"]], @receiver.url, [], {})
  end

  def admitted_of(limits, records)
    runtime = @native::Runtime.create([["service.name", "native-test"]], @receiver.url, [], {delay: 30.0}.merge(limits))
    returned = plan("return", "int", "result", runtime: runtime)
    records.times { |value| runtime.record(returned, nil, 1, value) }
    runtime.stats.values_at("admitted", "queue_full")
  ensure
    runtime&.close(0)
    runtime&.finish
  end

  def test_capture_refuses_to_arm_without_the_fork_guard
    skip unless Process.const_defined?(:CLOCK_BOOTTIME)

    deadline = Process.clock_gettime(Process::CLOCK_BOOTTIME, :nanosecond) + 10_000_000_000
    rules = [[1, true, [[true, nil]], nil, [nil, nil]]]
    @native._set_fork_guarded(false)
    refute @native.arm_observation_checks(1, deadline, rules)
    assert_nil @native.observe_entry(1, 41)
    assert_empty @native.take_observation_records(1)
    @native._set_fork_guarded(true)
    assert @native.arm_observation_checks(1, deadline, rules), "a refused arm must not own the plan"
    assert_equal 1, @native.observe_entry(1, 41)
  ensure
    @native.clear_observation_checks
    @native._set_fork_guarded(true)
  end

  def test_limits_resolve_precedence_missing_invalid_and_out_of_range_values
    assert_equal [1, 2], admitted_of({:max_records => 1, "max_records" => 5}, 3), "the Symbol key wins"
    assert_equal [2, 1], admitted_of({max_records: 2.9}, 3), "a fraction rounds down"
    [{}, {max_records: Float::NAN}, {max_records: 0}, {max_records: -5}, {max_records: "many"}].each do |limits|
      assert_equal [10_000, 1], admitted_of(limits, 10_001), "#{limits.inspect} takes the default"
    end
    assert_equal [10_001, 0], admitted_of({max_records: Float::INFINITY}, 10_001), "infinity takes the bound"
  end

  def settings(limits)
    @native::Runtime.create([["service.name", "native-test"]], @receiver.url, [], limits)._settings
  end

  def test_a_nan_delay_takes_the_one_second_default
    assert_equal 1.0, settings({delay: Float::NAN})["delay"]
    assert_equal 0.25, settings({delay: 0.25})["delay"]
  end

  def test_integers_past_64_bits_clamp_without_a_warning
    warnings = Thread.current[:collected_warnings] = []
    verbose = $VERBOSE
    $VERBOSE = true
    huge = 1 << 2048
    resolved = settings({max_records: huge, max_bytes: -huge, delay: huge, initial_backoff: -huge})
    assert_equal [10_000_000.0, 32.0 * 1024 * 1024, 3600.0, 0.001],
      resolved.values_at("max_records", "max_bytes", "delay", "initial_backoff")
    runtime = @native::Runtime.create([["service.name", "native-test"]], @receiver.url, [], {})
    runtime.close(huge)
    assert runtime.finish
    other = @native::Runtime.create([["service.name", "native-test"]], @receiver.url, [], {})
    other.close(-huge)
    assert other.finish
    assert_empty warnings
  ensure
    $VERBOSE = verbose
    Thread.current[:collected_warnings] = nil
  end

  class Interrupted < StandardError; end

  # A runtime whose sender holds 3 records in a request a silent receiver never answers.
  def held_runtime
    silent = TCPServer.new("127.0.0.1", 0)
    runtime = @native::Runtime.create([["service.name", "native-test"]],
      "http://127.0.0.1:#{silent.addr[1]}/v1/observations/batches", [], {delay: 0.01})
    runtime.routing(1, false)
    runtime.start
    returned = plan("return", "int", "result", runtime: runtime)
    3.times { |value| runtime.record(returned, nil, 1, value) }
    sleep 0.2
    [runtime, silent]
  end

  def assert_finished_cleanly(runtime)
    stats = runtime.stats
    assert_equal [0, 0], stats.values_at("outstanding_records", "queued_records"), stats.inspect
    assert_equal 3, counted(runtime, "shutdown_abandoned") + stats.fetch("delivery.accepted", 0), stats.inspect
  end

  def test_an_interrupt_during_finish_is_raised_after_its_cleanup
    runtime, silent = held_runtime
    worker = Thread.new do
      Thread.current.report_on_exception = false
      runtime.close(1.0)
      runtime.finish
    end
    sleep 0.3
    worker.raise(Interrupted, "stop")
    assert_raises(Interrupted) { worker.join }
    assert_finished_cleanly(runtime)

    killed, silent2 = held_runtime
    worker = Thread.new do
      killed.close(1.0)
      killed.finish
    end
    sleep 0.3
    worker.kill
    assert_nil worker.join(5)&.value
    refute worker.alive?
    assert_finished_cleanly(killed)
  ensure
    silent&.close
    silent2&.close
  end

  def test_an_interrupt_pending_before_finish_waits_for_its_cleanup
    unstarted = @native::Runtime.create([["service.name", "native-test"]], @receiver.url, [], {})
    returned = plan("return", "int", "result", runtime: unstarted)
    3.times { |value| unstarted.record(returned, nil, 1, value) }
    unstarted.close(0)
    raised = [false]
    worker = Thread.new do
      Thread.current.report_on_exception = false
      # Spinning is not blocking, so the raise waits for finish's release of the VM lock.
      Thread.handle_interrupt(Interrupted => :on_blocking) do
        nil until raised[0]
        unstarted.finish
      end
    end
    sleep 0.1
    worker.raise(Interrupted, "stop")
    raised[0] = true
    assert_raises(Interrupted) { worker.join }
    assert_equal [3, 0, 0], unstarted.stats.values_at("shutdown_abandoned", "outstanding_records", "queued_records")
  end

  # A CA and a certificate it signed for a loopback HTTPS receiver.
  def synthetic_tls(san = "IP:127.0.0.1")
    ca_key = OpenSSL::PKey::EC.generate("prime256v1")
    ca = OpenSSL::X509::Certificate.new
    ca.version = 2
    ca.serial = 1
    ca.subject = ca.issuer = OpenSSL::X509::Name.parse("/CN=struct-test-ca")
    ca.public_key = ca_key
    ca.not_before = Time.now - 60
    ca.not_after = Time.now + 3600
    extensions = OpenSSL::X509::ExtensionFactory.new(ca, ca)
    ca.add_extension(extensions.create_extension("basicConstraints", "CA:TRUE", true))
    ca.add_extension(extensions.create_extension("keyUsage", "keyCertSign,cRLSign", true))
    ca.sign(ca_key, OpenSSL::Digest.new("SHA256"))
    key = OpenSSL::PKey::EC.generate("prime256v1")
    leaf = OpenSSL::X509::Certificate.new
    leaf.version = 2
    leaf.serial = 2
    leaf.subject = OpenSSL::X509::Name.parse("/CN=127.0.0.1")
    leaf.issuer = ca.subject
    leaf.public_key = key
    leaf.not_before = Time.now - 60
    leaf.not_after = Time.now + 3600
    extensions = OpenSSL::X509::ExtensionFactory.new(ca, leaf)
    leaf.add_extension(extensions.create_extension("subjectAltName", san, false))
    leaf.add_extension(extensions.create_extension("extendedKeyUsage", "serverAuth", false))
    leaf.sign(ca_key, OpenSSL::Digest.new("SHA256"))
    [ca, leaf, key]
  end

  def test_routing_refuses_invalid_proxies_and_accepts_an_explicit_direct_route
    refute @runtime.routing(2, true, "https://proxy.invalid")
    refute @runtime.routing(2, true, "socks5://proxy.invalid")
    refute @runtime.routing(2, true, "http://proxy.invalid:99999")
    refute @runtime.routing(2, true, nil, nil)
    assert @runtime.routing(3, false, nil)
    @runtime.record(plan("return", "int", "result"), nil, 1, 7)
    assert_equal 1, stored.size
  end

  def with_proxy_batch
    proxy = TCPServer.new("127.0.0.1", 0)
    runtime = @native::Runtime.create([["service.name", "native-test"]],
      "https://receiver.invalid/v1/observations/batches", [["X-Struct-Ingest-Key", "sk-test"]],
      {delay: 0.01, initial_backoff: 0.05, attempt_timeout: 1.0})
    assert runtime.routing(1, true, "http://user:pass@127.0.0.1:#{proxy.addr[1]}")
    runtime.start
    proxy_connect(proxy) do |probe|
      probe.write("HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n")
    end
    assert wait_until { runtime.delivery_status["probe"] }
    assert_equal "proxy", runtime.delivery_status["probe"]
    runtime.record(plan("return", "int", "result", runtime: runtime), nil, 1, 7)
    yield runtime, proxy
  ensure
    runtime&.close(0.5)
    runtime&.finish
    proxy&.close
  end

  def proxy_connect(proxy)
    socket = Timeout.timeout(10) { proxy.accept }
    connect = Timeout.timeout(10) { socket.gets("\r\n\r\n") }
    assert_match(/\ACONNECT receiver\.invalid:443 HTTP\/1\.1/, connect)
    assert_match(/proxy-authorization: Basic #{["user:pass"].pack("m0")}/i, connect)
    refute_match(/x-struct-ingest-key/i, connect)
    yield socket
  ensure
    socket&.close
  end

  def proxy_tls(runtime, socket, name)
    ca, leaf, key = synthetic_tls("DNS:#{name}")
    context = OpenSSL::SSL::SSLContext.new
    context.cert, context.key, context.extra_chain_cert = leaf, key, [ca]
    socket.write("HTTP/1.1 200 Connection Established\r\n\r\n")
    server = Thread.new do
      tls = OpenSSL::SSL::SSLSocket.new(socket, context)
      begin
        tls.accept
      rescue OpenSSL::SSL::SSLError, EOFError, Errno::ECONNRESET
        next nil
      end
      headers = tls.gets("\r\n\r\n")
      body = tls.read(Integer(headers[/content-length: *(\d+)/i, 1]))
      tls.write("HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
      [headers, body]
    ensure
      tls&.close
    end
    number, host, chain = Timeout.timeout(10) { loop { (asked = runtime.trust_wait(1.0)) and break asked } }
    assert_equal "receiver.invalid", host
    assert_equal [leaf.to_der, ca.to_der], chain
    store = OpenSSL::X509::Store.new
    store.add_cert(ca)
    cert = OpenSSL::X509::Certificate.new(chain.first)
    yield number, store.verify(cert) && OpenSSL::SSL.verify_certificate_identity(cert, host)
    Timeout.timeout(10) { server.value }
  ensure
    server&.kill
  end

  def test_http_proxy_tunnels_to_the_receiver_ruby_verifies
    with_proxy_batch do |runtime, proxy|
      proxy_connect(proxy) do |socket|
        refused = proxy_tls(runtime, socket, "wrong.invalid") do |number, trusted|
          refute trusted
          runtime.trust_answer(number, trusted)
        end
        assert_nil refused
        assert wait_until { runtime.delivery_status["failure"] == "tls_untrusted" }
        assert_equal 0, runtime.stats.fetch("delivery.acceptance_unknown")
      end

      proxy_connect(proxy) do |socket|
        started = Process.clock_gettime(Process::CLOCK_MONOTONIC)
        sleep 0.65
        unanswered = proxy_tls(runtime, socket, "receiver.invalid") do |_, trusted|
          assert trusted
        end
        assert_nil unanswered
        assert wait_until { runtime.delivery_status["failure"] == "connect_timeout" }
        elapsed = Process.clock_gettime(Process::CLOCK_MONOTONIC) - started
        assert_operator elapsed, :<, 1.3, "CONNECT and trust share the one-second connection budget"
        assert_equal 0, runtime.stats.fetch("delivery.acceptance_unknown")
      end

      proxy_connect(proxy) do |socket|
        headers, body = proxy_tls(runtime, socket, "receiver.invalid") do |number, trusted|
          assert trusted
          runtime.trust_answer(number, trusted)
        end
        assert_match(/\APOST \/v1\/observations\/batches /, headers)
        assert_match(/user-agent: *struct-sdk-ruby-native/i, headers)
        refute_match(/proxy-authorization/i, headers)
        assert_match(/x-struct-ingest-key: *sk-test/i, headers)
        assert_equal [7], @native.decode_batch(body, @encodings).map { |_, attributes| attributes["quote.units"] }
      end
      assert wait_until { runtime.stats["outstanding_records"].zero? }
      assert_equal [1, 0], runtime.stats.values_at("delivery.accepted", "delivery.acceptance_unknown")
    end
  end

  def test_shutdown_during_connect_settles_the_unsent_record_once
    with_proxy_batch do |runtime, proxy|
      proxy_connect(proxy) do |socket|
        started = Process.clock_gettime(Process::CLOCK_MONOTONIC)
        runtime.close(0.1)
        refute runtime.finish
        assert_operator Process.clock_gettime(Process::CLOCK_MONOTONIC) - started, :<, 0.35
        assert_equal [0, 0], runtime.stats.values_at("outstanding_records", "delivery.acceptance_unknown")
        assert_equal 1, counted(runtime, "shutdown_abandoned")
        assert_empty Timeout.timeout(5) { socket.read }
      end
      assert wait_until { runtime.stats["delivery.senders"].zero? }
      assert_equal 1, counted(runtime, "shutdown_abandoned")
      assert_equal [0, 0], runtime.stats.values_at("outstanding_records", "delivery.acceptance_unknown")
    end
  end

  # Over TLS, Ruby judges the server's chain: `trust_wait` hands it the name and the chain, server
  # certificate first, and the connection is used only on a `trust_answer` of true. A refusal, or
  # no answer within 2 s, sends nothing, and the batch is retried.
  def test_a_tls_server_chain_is_judged_by_ruby
    ca, leaf, key = synthetic_tls
    context = OpenSSL::SSL::SSLContext.new
    context.cert = leaf
    context.key = key
    context.extra_chain_cert = [ca]
    tcp = TCPServer.new("127.0.0.1", 0)
    tls = OpenSSL::SSL::SSLServer.new(tcp, context)
    posts = Queue.new
    server = Thread.new do
      loop do
        client = tls.accept
        head = +""
        head << client.readpartial(1) until head.end_with?("\r\n\r\n")
        length = head[/content-length: *(\d+)/i, 1].to_i
        client.read(length) if length.positive?
        posts << head if head.start_with?("POST ")
        client.write("HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        client.close
      rescue IOError, SystemCallError, OpenSSL::SSL::SSLError
        nil
      end
    end
    runtime = @native::Runtime.create([["service.name", "native-test"]],
      "https://127.0.0.1:#{tcp.addr[1]}/v1/observations/batches", [], {delay: 0.01, initial_backoff: 0.05})
    assert runtime.routing(1, true)
    runtime.start
    runtime.record(plan("return", "int", "result", runtime: runtime), nil, 1, 7)
    question = -> { Timeout.timeout(10) { loop { (asked = runtime.trust_wait(1.0)) and break asked } } }
    number, host, chain = question.call
    assert_equal "127.0.0.1", host
    assert_equal [leaf.to_der, ca.to_der], chain
    runtime.trust_answer(number, false)
    question.call
    assert_raises(ThreadError) { posts.pop(true) }
    started = Process.clock_gettime(Process::CLOCK_MONOTONIC)
    number, = question.call
    assert_operator Process.clock_gettime(Process::CLOCK_MONOTONIC) - started, :>=, 1.5, "an unanswered question waits 2 s"
    runtime.trust_answer(number, true)
    Timeout.timeout(10) { posts.pop }
    runtime.close(5.0)
    assert runtime.finish
    assert_equal 1, runtime.stats.fetch("delivery.accepted", 0)
    assert_nil runtime.trust_wait(0.1), "no question once finished"
    assert_equal 0, runtime.versions_refused, "TLS 1.3 was spoken"
  ensure
    server&.kill
    tcp&.close
  end

  # The native client speaks only TLS 1.3. A server that speaks at most TLS 1.2 refuses its
  # handshake with a protocol_version alert: no chain is handed to Ruby, nothing is sent, and
  # `versions_refused` counts each refusal, so the worker can switch to its Ruby sender.
  def test_a_server_without_tls13_refuses_the_handshake_and_is_counted
    ca, leaf, key = synthetic_tls
    context = OpenSSL::SSL::SSLContext.new
    context.cert, context.key, context.extra_chain_cert = leaf, key, [ca]
    context.max_version = OpenSSL::SSL::TLS1_2_VERSION
    tcp = TCPServer.new("127.0.0.1", 0)
    tls = OpenSSL::SSL::SSLServer.new(tcp, context)
    refusals = Queue.new
    server = Thread.new do
      loop do
        tls.accept.close
      rescue OpenSSL::SSL::SSLError => error
        refusals << error.message
      rescue IOError, SystemCallError
        nil
      end
    end
    runtime = @native::Runtime.create([["service.name", "native-test"]],
      "https://127.0.0.1:#{tcp.addr[1]}/v1/observations/batches", [], {delay: 0.01, initial_backoff: 0.05})
    assert runtime.routing(1, true)
    runtime.start
    runtime.record(plan("return", "int", "result", runtime: runtime), nil, 1, 7)
    Timeout.timeout(10) { sleep 0.01 until runtime.versions_refused.positive? }
    assert_match(/unsupported protocol|version/i, Timeout.timeout(5) { refusals.pop })
    assert_nil runtime.trust_wait(0.2), "no chain reaches Ruby"
    Timeout.timeout(10) { sleep 0.01 until runtime.delivery_status["failure"] }
    assert_equal "tls", runtime.delivery_status["failure"]
    runtime.close(0.0)
    runtime.finish
    assert_equal 0, runtime.stats.fetch("delivery.accepted", 0)
  ensure
    server&.kill
    tcp&.close
  end

  # Ruby's answers wait no longer than the attempt: with a 1 s attempt (the shortest base and 1 s
  # for the batch's first 64 KiB), an unanswered trust
  # question ends with the attempt, as a connect timeout, not after 2 s as a refusal; and an
  # unanswered method fence before the first write ends with it too, as a connect timeout,
  # retried, not as a withdrawal that would retire the batch. Answers in time then deliver it.
  def test_waits_on_ruby_end_with_the_attempt
    ca, leaf, key = synthetic_tls
    context = OpenSSL::SSL::SSLContext.new
    context.cert, context.key, context.extra_chain_cert = leaf, key, [ca]
    tcp = TCPServer.new("127.0.0.1", 0)
    tls = OpenSSL::SSL::SSLServer.new(tcp, context)
    posts = Queue.new
    server = Thread.new do
      loop do
        client = tls.accept
        head = +""
        head << client.readpartial(1) until head.end_with?("\r\n\r\n")
        length = head[/content-length: *(\d+)/i, 1].to_i
        client.read(length) if length.positive?
        posts << head if head.start_with?("POST ")
        client.write("HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        client.close
      rescue IOError, SystemCallError, OpenSSL::SSL::SSLError
        nil
      end
    end
    runtime = @native::Runtime.create([["service.name", "native-test"]],
      "https://127.0.0.1:#{tcp.addr[1]}/v1/observations/batches", [],
      {delay: 0.01, initial_backoff: 0.05, attempt_timeout: 0.01})
    assert runtime.routing(1, true)
    runtime.start
    runtime.record(plan("return", "int", "result", runtime: runtime), nil, 1, 7)
    clock = -> { Process.clock_gettime(Process::CLOCK_MONOTONIC) }
    question = -> { Timeout.timeout(10) { loop { (asked = runtime.trust_wait(1.0)) and break asked } } }
    question.call
    asked = clock.call
    Timeout.timeout(10) { sleep 0.01 until runtime.delivery_status["failure"] }
    assert_equal "connect_timeout", runtime.delivery_status["failure"], "the trust wait ended with the attempt"
    assert_operator clock.call - asked, :<, 1.9, "not the full 2 s"

    runtime.fence_on(true)
    fence = true
    answering = Thread.new do
      loop do
        if (asked = runtime.trust_wait(0.05))
          runtime.trust_answer(asked[0], true)
        end
        next if fence

        (through = runtime.fence_wait(0.05)) and runtime.fence_answer(through, true)
      end
    end
    Timeout.timeout(10) { loop { runtime.fence_wait(1.0) and break } }
    fenced = clock.call
    lapsed = lambda do
      status = runtime.delivery_status
      status["failure_age"] && status["failure_age"] < clock.call - fenced && status
    end
    status = Timeout.timeout(10) { loop { (seen = lapsed.call) and break seen; sleep 0.01 } }
    assert_equal "connect_timeout", status["failure"], "the fence wait ended with the attempt"
    assert_raises(ThreadError) { posts.pop(true) }
    assert_equal 0, runtime.stats.fetch("delivery.retired", 0), "a lapsed fence wait retires nothing"
    fence = false
    Timeout.timeout(10) { posts.pop }
    runtime.close(5.0)
    assert runtime.finish
    assert_equal 1, runtime.stats.fetch("delivery.accepted", 0)
  ensure
    answering&.kill
    server&.kill
    tcp&.close
  end

  def test_hash_keys_match_as_string_eql
    {
      ["abc", "abc"] => true,
      [String.new("abc", encoding: Encoding::US_ASCII), "abc"] => true,
      [String.new("abc", encoding: Encoding::BINARY), "abc"] => true,
      ["é", "é"] => true,
      [String.new("\xC3\xA9", encoding: Encoding::BINARY), "é"] => false,
      [String.new("\xC3\xA9", encoding: Encoding::US_ASCII), "é"] => false,
      [String.new("abc", encoding: Encoding::UTF_16LE), "abc"] => false,
      ["abd", "abc"] => false,
    }.each do |(key, literal), expected|
      assert_equal expected, @native._key_equals(key, literal), "#{key.inspect} (#{key.encoding}) vs #{literal}"
      assert_equal expected, key.eql?(literal), "Ruby agrees for #{key.inspect}"
    end
    assert @native._key_equals(String.new("", encoding: Encoding::UTF_16LE), "")
    assert String.new("", encoding: Encoding::UTF_16LE).eql?("")
  end

  def keeper_thread_ids
    Dir.glob("/proc/self/task/*/comm").filter_map do |path|
      File.basename(File.dirname(path)) if File.read(path).strip == "struct-obs-ring"
    rescue Errno::ENOENT, Errno::ESRCH
      nil
    end
  end

  def wait_until(seconds = 5)
    deadline = Process.clock_gettime(Process::CLOCK_MONOTONIC) + seconds
    sleep 0.02 until yield || Process.clock_gettime(Process::CLOCK_MONOTONIC) > deadline
    yield
  end

  # Builds a runtime that is never closed or finished, keeps only its plan, and records 3
  # records it never sends (its senders stay off) or holds in a request a silent receiver never
  # answers. Returns the plan and a weak reference to the runtime.
  def abandoned_runtime(url, started)
    runtime = @native::Runtime.create([["service.name", "native-test"]], url, [], {delay: 0.01})
    if started
      runtime.routing(1, false)
      runtime.start
    end
    returned = plan("return", "int", "result", runtime: runtime)
    3.times { |value| runtime.record(returned, nil, 1, value) }
    yield returned if block_given?
    [returned, WeakRef.new(runtime)]
  end

  def collect(refs)
    GC.start(full_mark: true, immediate_sweep: true)
    refs.none?(&:weakref_alive?)
  end

  def test_a_runtime_collected_without_shutdown_stops_its_keeper_and_drops_its_records
    skip "reads thread names from /proc" unless File.directory?("/proc/self/task")
    @runtime.close(0.5)
    @runtime.finish
    keepers = keeper_thread_ids
    kept = Thread.new { Array.new(20) { abandoned_runtime(@receiver.url, false) } }.value
    assert collect(kept.map(&:last)), "the runtimes were collected"
    kept.each do |plan, _|
      assert_equal [0, 0], plan._queue_stats.values_at("queued_records", "outstanding_records")
    end
    assert wait_until { (keeper_thread_ids - keepers).empty? }, "no keeper outlives its runtime"

    silent = TCPServer.new("127.0.0.1", 0)
    held, ref = Thread.new do
      abandoned_runtime("http://127.0.0.1:#{silent.addr[1]}/v1/observations/batches", true) do |registered|
        assert wait_until { registered._queue_stats.values_at("queued_records", "outstanding_records") == [0, 3] },
          "the senders hold all three records without a reply"
      end
    end.value
    assert collect([ref])
    silent.close
    assert wait_until { held._queue_stats.values_at("queued_records", "outstanding_records") == [0, 0] },
      held._queue_stats.inspect
    assert wait_until { (keeper_thread_ids - keepers).empty? }
  ensure
    silent&.close unless silent&.closed?
  end

  # A valid encoding padded with JSON whitespace to about `bytes`, as a large definition would be.
  def padded_plan(runtime, bytes)
    json = encoding([{"name" => "quote.units", "type" => "int"}], "quote.return")
    @encodings = (@encodings || []) << json
    padded = json + (" " * (bytes - json.bytesize))
    runtime.register({
      "kind" => "return", "encoding" => padded, "encoding_id" => Digest::SHA256.hexdigest(json),
      "definition_id" => DEFINITION, "output_id" => OUTPUT, "observation" => "obs_test",
      "event_name" => "quote.return", "severity" => "INFO", "attributes" => [["quote.units", "captured"]],
      "reads" => [["captured", "int", "result"]], "function" => "Acme::Checkout#quote",
      "file" => "app/services/acme/checkout.rb", "line" => 3,
    })
  end

  def test_plan_encodings_share_one_bounded_allowance_until_their_records_drain
    size = 60_000
    runtime = @native::Runtime.create([["service.name", "native-test"]], @receiver.url, [], {delay: 0.01})
    assert_nil padded_plan(runtime, 2 * 64 * 1024 + 1), "one encoding over 128 KiB registers nothing"
    plans = []
    while (registered = padded_plan(runtime, size))
      plans << registered
      flunk "no bound" if plans.size > 1000
    end
    assert_equal (8 * 1024 * 1024) / size, plans.size
    assert_equal plans.size * size, runtime.stats["compact_encoding_bytes"]
    plans.each_with_index { |kept, index| assert runtime.record(kept, nil, 1, index) }
    count = plans.size
    plans = nil
    3.times { GC.start(full_mark: true, immediate_sweep: true) }
    assert_nil padded_plan(runtime, size), "replaced plans keep their room while their records wait"
    assert_equal count * size, runtime.stats["compact_encoding_bytes"]

    runtime.routing(1, false)
    runtime.start
    assert wait_until(10) { runtime.stats["outstanding_records"].zero? }
    registered = nil
    assert(wait_until(10) do
      GC.start(full_mark: true, immediate_sweep: true)
      registered = padded_plan(runtime, size)
    end, "room comes back once the records are sent")
    assert_operator runtime.stats["compact_encoding_bytes"], :<, count * size
  ensure
    runtime&.close(1.0)
    runtime&.finish
  end

  def test_arguments_are_read_as_they_are_and_never_converted
    calls = 0
    converts = Object.new
    %i[to_str to_ary to_hash to_int].each do |name|
      converts.define_singleton_method(name) do
        calls += 1
        GC.start
        name == :to_ary ? [] : name == :to_hash ? {} : name == :to_int ? 1 : "x"
      end
    end
    service = [["service.name", "native-test"]]
    assert_nil @native::Runtime.create([["service.name", converts]], @receiver.url, [], {})
    assert_nil @native::Runtime.create(converts, @receiver.url, [], {})
    assert_nil @native::Runtime.create(service, converts, [], {})
    assert_nil @native::Runtime.create(service, @receiver.url, [["X-Struct-Ingest-Key", converts]], {})
    assert_nil @native::Runtime.create(service, @receiver.url, [converts], {})
    assert_nil @native::Runtime.create(service, @receiver.url, [], converts)
    refute @runtime.routing(converts, false)
    refute @runtime.routing(2, true, converts)
    assert_nil @runtime.trust_wait(converts)
    @runtime.trust_answer(converts, true)
    [converts, nil, -1, 1.5].each { |asked| @runtime.fence_answer(asked, true) }
    assert_nil @runtime.register(converts)
    spec = ->(changes) { base_spec.merge(changes) }
    assert_nil @runtime.register(spec.call("event_name" => converts))
    assert_nil @runtime.register(spec.call("line" => converts))
    assert_nil @runtime.register(spec.call("attributes" => [["quote.units", converts]]))
    assert_nil @runtime.register(spec.call("reads" => [converts]))
    assert_nil @runtime.register(spec.call("encoding" => converts))
    runtime = @native::Runtime.create(service, @receiver.url, [], {max_records: converts})
    assert runtime, "a limit that is not a number takes its default"
    returned = @runtime.register(base_spec)
    refute @runtime.record(converts, nil, 1, 1)
    refute @runtime.record(returned, converts, 1, 1)
    refute @runtime.record(returned, nil, converts, 1)
    runtime.close(converts)
    assert runtime.finish
    assert_equal 0, calls
    assert @runtime.register(base_spec), "the unchanged spec registers"
  end

  def base_spec
    json = encoding([{"name" => "quote.units", "type" => "int"}], "quote.return")
    @encodings = (@encodings || []) << json
    {"kind" => "return", "encoding" => json, "encoding_id" => Digest::SHA256.hexdigest(json),
     "definition_id" => DEFINITION, "output_id" => OUTPUT, "observation" => "obs_test",
     "event_name" => "quote.return", "severity" => "INFO", "attributes" => [["quote.units", "captured"]],
     "reads" => [["captured", "int", "result"]], "function" => "Acme::Checkout#quote",
     "file" => "app/services/acme/checkout.rb", "line" => 3}
  end

  def test_arguments_built_on_the_fly_survive_compaction
    skip "GC.compact is unavailable" unless GC.respond_to?(:compact)
    20.times do |round|
      resource = Array.new(30) { |index| ["acme.key.#{round}.#{index}", "value-#{round}-#{index}-" * 20] } +
                 [["acme.count.#{round}", round * 1000]]
      headers = Array.new(10) { |index| ["X-Acme-#{index}", "header-#{round}-#{index}" * 5] } +
                [["X-Struct-Ingest-Key", "sk-test".dup]]
      expected_resource = resource.map { |key, value| [key.dup, value.is_a?(String) ? value.dup : value] }
      expected_headers = headers.map { |name, value| [name.downcase, value.dup] }
      runtime = @native::Runtime.create(resource, @receiver.url.dup, headers, {"delay" => 0.01})
      assert runtime
      resource = headers = nil
      GC.compact
      assert runtime.routing(1, false)
      runtime.start
      returned = runtime.register(base_spec.transform_values { |value| value.is_a?(String) ? value.dup : value })
      GC.compact
      assert runtime.record(returned, nil, 1, round)
      runtime.close(5.0)
      assert runtime.finish
      head, body = @receiver.next_body
      expected_headers.each do |name, value|
        assert_includes head, "#{name}: #{value}\r\n", "round #{round}"
      end
      assert_equal expected_resource, @native.decode_resource(body, @encodings.uniq), "round #{round}"
      records = @native.decode_batch(body, @encodings.uniq)
      assert_equal [round], records.map { |_, attributes| attributes["quote.units"] }
    end
  end

  def test_an_oversized_encoding_is_refused_before_it_is_copied
    small = base_spec
    [2, 16, 128].each do |mebibytes|
      huge = "x" * (mebibytes << 20)
      held = @runtime.stats["compact_encoding_bytes"]
      assert_nil @runtime.register(small.merge("encoding" => huge)), "#{mebibytes} MiB"
      assert_equal held, @runtime.stats["compact_encoding_bytes"]
    end
    assert @runtime.register(small)
  end
end
