# frozen_string_literal: true

# The installed-gem check the gem lane runs on each platform, in a clean bundle with only this
# gem: the extension loads for the running Ruby, records entry and return events against a real
# encoding, and Rust delivery posts one gzip'd format 2 batch to a local receiver.
#
#   ruby test/installed_check.rb --expect native|generic [--receipt out.json]

require "json"
require "socket"
require "timeout"
require "zlib"
require "digest"
require "rbconfig"
require "struct_sdk_native"

def check_observation_capture(native)
  return unless Process.const_defined?(:CLOCK_BOOTTIME)

  expiry = -> { Process.clock_gettime(Process::CLOCK_BOOTTIME, :nanosecond) + 10_000_000_000 }
  call = ->(arg, selected:) do
    native.observe_return(1, native.observe_entry(1, arg, selected), (begin; arg; end))
  end

  object = Object.new
  def object.to_int = raise("must not call the app's conversion")
  abort "pause accepted without a capture plan" if native.pause_observation_checks
  abort "a dormant check issued a ticket" unless native.observe_entry(1, object).nil?
  abort "a dormant check changed the value" unless call.call(object, selected: 1).equal?(object)

  if Process.respond_to?(:fork)
    status = Process.wait2(fork do
      rules = [[1, nil, [], true, [true, nil]]]
      exit!(false) unless native.arm_observation_checks(1, expiry.call, rules)
      ticket = native.observe_entry(1)
      exit!(false) unless ticket == 1
      nested_status = Process.wait2(fork do
        exit!(native.observe_entry(1).nil? && native.observe_return(1, ticket, object).equal?(object) &&
          native.take_observation_records(1).empty? && !native.arm_observation_checks(2, expiry.call, rules))
      end).last
      native.observe_return(1, ticket, 91)
      exit!(nested_status.success? && native.take_observation_records(1).dig(0, 4) == [[4, 91]])
    end).last
    abort "a preloaded worker could not arm its own plan" unless status.success?
  end

  rules = [
    [1, true, [[nil, nil], [true, nil]], true, [true, nil]],
    [16_383, nil, [], true, [nil, nil]],
    [2, true, [[true, nil]] * 8, nil, [nil, nil]],
  ]
  abort "no capture plan" unless native.arm_observation_checks(1, expiry.call, rules)
  abort "an unselected site issued a ticket" unless native.observe_entry(3, object).nil?
  abort "a non-integer site issued a ticket" unless native.observe_entry(object, 1).nil?
  before = Process.clock_gettime(Process::CLOCK_REALTIME, :nanosecond)
  abort "capture changed the value" unless call.call(object, selected: 71).equal?(object)
  after = Process.clock_gettime(Process::CLOCK_REALTIME, :nanosecond)
  abort "same-generation renewal failed" unless native.arm_observation_checks(1, expiry.call, rules.reverse)
  abort "same generation changed its rules" if native.arm_observation_checks(1, expiry.call, rules.take(1))
  abort "the capture queue ignored its limit" unless native.take_observation_records(0).empty?
  rows = native.take_observation_records(1) + native.take_observation_records(5)
  abort "wrong capture timestamp" unless rows.all? { |row| row[3].between?(before, after) }
  abort "wrong entry and return rows: #{rows}" unless rows.map { |s, g, p, _, f| [s, g, p, f] } ==
    [[1, 1, 1, [[0], [4, 71]]], [1, 1, 2, [[6]]]]

  ticket = native.observe_entry(16_383, object)
  abort "a return-only site issued no ticket" unless ticket == 1 && native.take_observation_records(10).empty?
  abort "a return-only check changed the value" unless native.observe_return(16_383, ticket, object).equal?(object)
  abort "return without a read did not enqueue an event" unless native.take_observation_records(1).dig(0, 4) == [[0]]
  native.observe_entry(2, nil, false, true, -(2**63), 2**63 - 1, 2**63, -(2**63) - 1, object)
  abort "wrong typed entry fields" unless native.take_observation_records(1).dig(0, 4) ==
    [[1], [2], [3], [4, -(2**63)], [4, 2**63 - 1], [5], [5], [6]]

  if Process.respond_to?(:fork)
    native.observe_entry(1, 1, 17)
    status = Process.wait2(fork do
      exit!(native.observe_entry(1, object).nil? && native.observe_return(1, 1, object).equal?(object) &&
        !native.pause_observation_checks && native.take_observation_records(1).empty? &&
        native.clear_observation_checks == 0 && !native.arm_observation_checks(2, expiry.call, rules))
    end).last
    abort "a child inherited capture authority" unless status.success?
    abort "the parent lost its queued record on fork" unless native.take_observation_records(1).dig(0, 4) ==
      [[0], [4, 17]]
  end

  experimental_warnings = Warning[:experimental]
  begin
    Warning[:experimental] = false
    actor = Ractor.new do
      writer = StructSDK::Native
      result = writer.observe_return(1, writer.observe_entry(1, 101), 101)
      old_method_blocked = RubyVM::YJIT.enabled? || begin
        writer::Runtime.create(nil, nil, nil, nil)
        false
      rescue Ractor::UnsafeError
        true
      end
      deadline = Process.clock_gettime(Process::CLOCK_BOOTTIME, :nanosecond) + 10_000_000_000
      result == 101 && writer.observe_entry(1).nil? && writer.take_observation_records(1).empty? &&
        !writer.pause_observation_checks &&
        writer.clear_observation_checks == 0 && writer.observation_capture_stats == {"queue_full" => 0} &&
        !writer.arm_observation_checks(2, deadline, []) && old_method_blocked
    end
    abort "capture did not stay inert in a foreign Ractor" unless actor.respond_to?(:take) ? actor.take : actor.value
  ensure
    Warning[:experimental] = experimental_warnings
  end

  before = Process.clock_gettime(Process::CLOCK_REALTIME, :nanosecond)
  call.call(19, selected: 71)
  old_ticket = native.observe_entry(1, 1, 2)
  after = Process.clock_gettime(Process::CLOCK_REALTIME, :nanosecond)
  abort "a foreign pause disarmed capture" unless old_ticket == 1
  abort "pause did not retain the plan" unless native.pause_observation_checks && native.pause_observation_checks
  abort "pause let the same generation rearm" if native.arm_observation_checks(1, expiry.call, rules)
  abort "pause let a new entry receive a ticket" unless native.observe_entry(1, object, 3).nil?
  abort "pause changed the value of a saved return" unless native.observe_return(1, old_ticket, object).equal?(object)
  rows = native.take_observation_records(1)
  abort "pause broke the drain limit" unless rows.length == 1
  rows += native.take_observation_records(1)
  abort "pause did not preserve the original capture timestamps" unless rows.all? { |row| row[3].between?(before, after) }
  abort "pause changed queued rows" unless rows.map { |s, g, p, _, f| [s, g, p, f] } ==
    [[1, 1, 1, [[0], [4, 71]]], [1, 1, 2, [[4, 19]]]]
  abort "pause recorded a return from a saved ticket" unless
    native.take_observation_records(1).map { |row| [row[2], row[4]] } == [[1, [[0], [4, 2]]]]
  abort "pause queued unexpected extra rows" unless native.take_observation_records(1).empty?
  abort "a replacement plan could not arm" unless native.arm_observation_checks(2, expiry.call, rules)
  native.observe_return(1, old_ticket, 1)
  abort "retired records or ticket survived replacement" unless native.take_observation_records(10).empty?

  original = RuntimeError.new("late interruption at the native return")
  trace = TracePoint.new(:c_return) { |point| raise original if point.method_id == :observe_return }
  begin
    trace.enable { call.call(19, selected: 2) }
    abort "a late interruption did not propagate"
  rescue RuntimeError => error
    abort "capture changed the late interruption" unless error.equal?(original)
  end
  abort "the body produced a value before the interruption" unless
    native.take_observation_records(5).map { |row| [row[2], row[4]] } == [[1, [[0], [4, 2]]], [2, [[4, 19]]]]

  abort "replacement plan did not capture" unless native.observe_entry(1, 1, 2) == 2
  abort "replacement plan did not pause" unless native.pause_observation_checks

  [false, true].each_with_index do |paused, index|
    generation = 3 + index
    arm_for = Process.clock_gettime(Process::CLOCK_BOOTTIME, :nanosecond) + 500_000_000
    abort "short lease did not arm" unless native.arm_observation_checks(generation, arm_for, rules)
    abort "a replacement kept the paused plan's rows" unless native.take_observation_records(1).empty?
    old_ticket = native.observe_entry(1, 1, 2)
    abort "short lease did not pause" if paused && !native.pause_observation_checks
    sleep 0.5
    native.observe_return(1, old_ticket, 1)
    abort "expired checks still record" unless native.observe_entry(1, 1, 2).nil? && native.take_observation_records(10).empty?
    abort "the expired generation was revived" if native.arm_observation_checks(generation, expiry.call, rules)
    abort "expired queue did not report a retired row" unless native.clear_observation_checks == 1
    abort "a cleared generation was reused" if native.arm_observation_checks(generation, expiry.call, rules)
  end

  abort "queue test plan did not arm" unless native.arm_observation_checks(5, expiry.call, rules)
  16_386.times { native.observe_entry(2) }
  abort "queue did not count overflow" unless native.observation_capture_stats == {"queue_full" => 2}
  abort "full capture queue did not pause" unless native.pause_observation_checks
  abort "paused full queue still admitted work" unless native.observe_entry(2).nil? &&
    native.observation_capture_stats == {"queue_full" => 2}
  abort "queue did not bound the pending rows" unless native.clear_observation_checks == 16_384
  abort "clear did not disarm the queue" unless native.observe_entry(2).nil? && native.clear_observation_checks == 0
  abort "clear reset the overflow total" unless native.observation_capture_stats == {"queue_full" => 2}
  abort "an empty plan did not arm" unless native.arm_observation_checks(6, expiry.call, [])
  abort "an empty plan authorized a site" unless native.observe_entry(1).nil?

  temporary = Process.clock_gettime(Process::CLOCK_BOOTTIME, :nanosecond) + 500_000_000
  invalid = [
    [1, temporary, [[true, nil]], true, [true, nil]],
    [1, temporary, [[nil, temporary + 1]], true, [true, nil]],
    [1, nil, [[temporary, nil]], true, [nil, nil]],
    [1, true, [], temporary, [true, nil]],
    [1, true, [], nil, [nil, temporary]],
    [1, true, [[nil, nil]] * 9, true, [nil, nil]],
    [1, 0, [], true, [nil, nil]],
    [1, false, [], true, [nil, nil]],
    [1, true, [true], true, [nil, nil]],
    [1, true, [[true]], true, [nil, nil]],
    [1, true, [[nil, nil, nil]], true, [nil, nil]],
    [1, true, [], true, nil],
  ]
  invalid.each do |rule|
    abort "an invalid grant was accepted: #{rule}" if native.arm_observation_checks(7, expiry.call, [rule])
  end

  grants = [
    [1, temporary, [[nil, nil], [temporary, nil]], true, [true, nil]],
    [2, true, [[temporary, nil], [true, nil]], nil, [nil, nil]],
    [3, nil, [], true, [temporary, nil]],
    [4, true, [[true, nil]], temporary, [temporary, nil]],
  ]
  abort "per-phase leases did not arm" unless native.arm_observation_checks(7, expiry.call, grants)
  old_ticket = native.observe_entry(1, 5, 71)
  native.observe_entry(2, 11, 12)
  native.observe_return(3, native.observe_entry(3), 13)
  native.observe_return(4, native.observe_entry(4, 14), 15)
  sleep 0.5
  abort "same-generation lease did not renew across the temporary deadlines" unless
    native.arm_observation_checks(7, expiry.call, grants.reverse)
  abort "a return-only site lost its ticket with the entry grant" unless native.observe_entry(1, 5, 72) == old_ticket && old_ticket == 7
  native.observe_return(1, old_ticket, 81)
  native.observe_entry(2, 21, 22)
  native.observe_return(3, native.observe_entry(3), 23)
  native.observe_return(4, native.observe_entry(4, 24), 25)
  rows = native.take_observation_records(20).map { |s, _, p, _, f| [s, p, f] }
  abort "independent capture leases changed rows: #{rows}" unless rows == [
    [1, 1, [[0], [4, 71]]],
    [2, 1, [[4, 11], [4, 12]]],
    [3, 2, [[4, 13]]],
    [4, 1, [[4, 14]]],
    [4, 2, [[4, 15]]],
    [1, 2, [[4, 81]]],
    [2, 1, [[0], [4, 22]]],
    [3, 2, [[0]]],
    [4, 1, [[4, 24]]],
  ]

  check_collection_capture(native, expiry)
end

def check_collection_capture(native, expiry)
  not_called = ->(*) { abort "a projection dispatched an application method" }
  array = [Object.new, []]
  hash = Hash.new(&not_called)
  hash[:one] = Object.new
  relation = Object.new
  array_subclass = Class.new(Array).new([1])
  hash_subclass = Class.new(Hash).new
  hash_subclass[:one] = 1
  [array, hash, relation, array_subclass, hash_subclass].each do |value|
    %i[length size count each [] to_a to_h to_int nil? instance_of? class].each do |method|
      value.define_singleton_method(method, &not_called)
    end
  end

  both = [true, true]
  count = [nil, true]
  rules = [[1, true, [both] * 8, true, count], [2, true, [count] * 4, nil, [nil, nil]]]
  abort "collection projection did not arm" unless native.arm_observation_checks(8, expiry.call, rules)
  ticket = native.observe_entry(1, array, hash, [], {}, array_subclass, hash_subclass, relation, nil)
  abort "a projected result changed identity" unless native.observe_return(1, ticket, hash).equal?(hash)
  ticket = native.observe_entry(2, nil, 81, false, 1 << 2_048)
  abort "a count-only plan returned the wrong ticket" unless ticket == 8
  rows = native.take_observation_records(4).map { |s, _, p, _, f| [s, p, f] }
  abort "collection counts dispatched or read the wrong value" unless rows == [
    [1, 1, [[7, 2], [7, 1], [7, 0], [7, 0], [6], [6], [6], [1]]],
    [1, 2, [[7, 1]]],
    [2, 1, [[6], [6], [6], [6]]],
  ]

  temporary = Process.clock_gettime(Process::CLOCK_BOOTTIME, :nanosecond) + 500_000_000
  rules = [
    [1, true, [[temporary, true], [true, temporary]], true, [true, temporary]],
    [2, nil, [], true, [temporary, true]],
  ]
  abort "independent projection grants did not arm" unless native.arm_observation_checks(9, expiry.call, rules)
  ticket = native.observe_entry(1, 10, array)
  native.observe_return(1, ticket, array)
  native.observe_return(2, native.observe_entry(2), 90)
  sleep 0.5
  abort "independent projection grants did not renew" unless native.arm_observation_checks(9, expiry.call, rules)
  native.observe_entry(1, 20, 31)
  native.observe_entry(1, array, array)
  native.observe_return(1, ticket, 47)
  native.observe_return(2, native.observe_entry(2), hash)
  native.observe_return(2, native.observe_entry(2), 91)
  rows = native.take_observation_records(10).map { |s, _, p, _, f| [s, p, f] }
  abort "one projection expiry affected another: #{rows}" unless rows == [
    [1, 1, [[4, 10], [7, 2]]],
    [1, 2, [[7, 2]]],
    [2, 2, [[4, 90]]],
    [1, 1, [[6], [4, 31]]],
    [1, 1, [[7, 2], [6]]],
    [1, 2, [[4, 47]]],
    [2, 2, [[7, 1]]],
    [2, 2, [[6]]],
  ]
end

expect = ARGV[ARGV.index("--expect") + 1]
receipt = ARGV.include?("--receipt") ? ARGV[ARGV.index("--receipt") + 1] : nil
spec = Gem.loaded_specs.fetch("struct-sdk-native")
result = {
  "gem_version" => spec.version.to_s, "gem_platform" => spec.platform.to_s, "ruby" => RUBY_VERSION,
  "ruby_platform" => RUBY_PLATFORM, "abi" => RbConfig::CONFIG["ruby_version"], "expect" => expect,
}
native = StructSDK::Native.extension

if expect == "generic"
  abort "the generic gem loaded an extension" if native
  abort "the generic gem holds a compiled file" if Dir.glob(File.join(spec.full_gem_path, "**/*.{so,bundle}")).any?
  result["extension"] = nil
else
  abort "no extension loaded" unless native
  abort "shutdown pause is not exposed" unless native.respond_to?(:pause_observation_checks)
  # Every warning the extension could raise reaches `Warning.warn` while `$VERBOSE` is true.
  warnings = []
  Warning.singleton_class.prepend(Module.new do
    define_method(:warn) do |message, category: nil, **|
      warnings << message unless category == :experimental && !Warning[:experimental]
    end
  end)
  $VERBOSE = true
  abort "built with the test surface" if native.respond_to?(:decode_batch) || native.respond_to?(:_observation_barrier)
  abort "wrong native interface" unless native::INTERFACE == 8
  path = $LOADED_FEATURES.find { |feature| feature.match?(%r{struct_sdk_native/.*struct_sdk_native\.(so|bundle)\z}) }
  result["extension"] = File.basename(File.dirname(path)) + "/" + File.basename(path)
  result["extension_sha256"] = Digest::SHA256.file(path).hexdigest
  check_observation_capture(native)

  server = TCPServer.new("127.0.0.1", 0)
  bodies = Queue.new
  receiver = Thread.new do
    loop do
      client = server.accept
      head = +""
      head << client.readpartial(1) until head.end_with?("\r\n\r\n")
      unless head.start_with?("POST ")
        # Rust delivery's start probe: any answer shows the route is there.
        client.write("HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        client.close
        next
      end
      length = head[/content-length: *(\d+)/i, 1].to_i
      body = +"".b
      body << client.readpartial(length - body.bytesize) while body.bytesize < length
      bodies << [head, body]
      client.write("HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
      client.close
    end
  end

  fields = [{"name" => "quote.units", "type" => "int"}]
  def encoding(fields, kind_name)
    definition = {"definition_id" => "def_#{'1' * 32}", "event_name" => kind_name, "fields" => fields,
                  "kind" => "event", "output_id" => "out_#{'2' * 32}", "severity" => "INFO", "static" => [],
                  "version" => 1}
    [JSON.generate(definition), Digest::SHA256.hexdigest(JSON.generate(definition))]
  end
  runtime = native::Runtime.create(
    [["service.name", "installed-check"], ["deployment.environment.name", "ci"], ["process.pid", Process.pid]],
    "http://127.0.0.1:#{server.addr[1]}/v1/observations/batches", [["X-Struct-Ingest-Key", "sk-check"]],
    {batch_records: 512, batch_bytes: 1 << 20, delay: 0.05},
  ) or abort "no runtime"
  runtime.routing(1, false)
  abort "no sender started" unless runtime.start.positive?
  plans = {
    "start" => [[["quote.units", "units"]], [["units", "int", 0]], fields],
    "return" => [[["quote.units", "result"]], [["result", "int", "result"]], fields],
    "snapshot" => [[["quote.units", "count"]], [["count", "int", 1]], fields],
  }.to_h do |kind, (attributes, reads, declared)|
    json, id = encoding(declared, "quote.#{kind}")
    plan = runtime.register({
      "kind" => kind, "encoding" => json, "encoding_id" => id, "definition_id" => "def_#{'1' * 32}",
      "output_id" => "out_#{'2' * 32}", "observation" => "obs_check", "event_name" => "quote.#{kind}",
      "severity" => "INFO", "attributes" => attributes, "reads" => reads,
      "function" => "Acme::Checkout#quote", "file" => "app/services/acme/checkout.rb", "line" => 3,
    }) or abort "#{kind} plan refused"
    [kind, plan]
  end
  captured_at = Process.clock_gettime(Process::CLOCK_REALTIME, :nanosecond)
  abort "start not recorded" unless runtime.record_captured(plans["start"], nil, 1, [7], captured_at)
  abort "snapshot not recorded" unless runtime.record_captured(plans["snapshot"], nil, 1, [Object.new, 2], captured_at)
  abort "return not recorded" unless runtime.record(plans["return"], nil, 1, 2**70)
  head, body = Timeout.timeout(10) { bodies.pop }
  abort "not gzip" unless head.match?(/content-encoding: *gzip/i)
  raw = Zlib.gunzip(body)
  abort "not format 2" unless raw.start_with?("SOC2")
  stats = runtime.stats
  abort "not admitted: #{stats}" unless stats["admitted"] == 3
  runtime.close(1.0)
  abort "senders did not end" unless runtime.finish
  # Integers past 64 bits clamp as limits and timeouts, read without Ruby's numeric conversion.
  huge = 1 << 2048
  [huge, -huge].each do |value|
    keys = %i[record_bytes batch_records batch_bytes delay max_records max_bytes retry_budget
              initial_backoff attempt_timeout]
    other = native::Runtime.create([["service.name", "installed-check"]], "http://127.0.0.1:1/", [],
                                   keys.to_h { |key| [key, value] }) or abort "no runtime for #{value.negative? ? "-" : ""}huge limits"
    other.close(value)
    abort "a huge-limit runtime did not finish" unless other.finish
  end
  abort "warnings: #{warnings}" unless warnings.empty?
  receiver.kill
  result["batch_bytes"] = raw.bytesize
  result["admitted"] = stats["admitted"]
end

result["passed"] = true
File.write(receipt, JSON.pretty_generate(result)) if receipt
puts JSON.generate(result)
