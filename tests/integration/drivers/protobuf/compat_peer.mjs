#!/usr/bin/env node
// Node compatibility and contract-mirror peer.
//
// This driver makes the Node entries in proto/v1/compat/vectors.json
// executable and exercises the shared Node modules under
// tests/integration/drivers/support that mirror proto/v1/WIRE.md. It never
// defines a second schema: it loads the committed descriptor through
// protocol.mjs.
//
// Usage:
//   node compat_peer.mjs --vectors [vectors.json]
//   node compat_peer.mjs --contracts
//
// A mismatch is reported on stderr and exits nonzero.

import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { PluginError } from '../support/errors.mjs'
import {
  codec,
  PROTOCOL_WINDOW,
  protocolVersionCompatibility,
  toBigInt,
} from '../support/protocol.mjs'
import { ID_LIMITS, assertRequestIdentity, validateId } from '../support/contracts/ids.mjs'
import { validateRequestTransportMetadata } from '../support/contracts/transport.mjs'
import {
  NOTICE_CATEGORIES,
  NOTICE_STATES,
  validateAttachmentMetadata,
  validateNotice,
} from '../support/contracts/source.mjs'

const here = dirname(fileURLToPath(import.meta.url))
const root = resolve(here, '../../../..')

function snake(name) {
  return name.replace(/[A-Z]/g, (letter) => `_${letter.toLowerCase()}`)
}

function camelName(name) {
  return name.replace(/_([a-z0-9])/g, (_, letter) => letter.toUpperCase())
}

function hasUnknownJsonField(proto, typeName, json) {
  if (!json || typeof json !== 'object' || Array.isArray(json)) return false
  const type = proto.type(typeName)
  return Object.keys(json).some(
    (key) =>
      !type.fieldsArray.some((field) => field.name === key || camelName(field.name) === key),
  )
}

// Parse the top-level protobuf wire keys so a binary vector can prove it
// carries a tag this descriptor does not know.
function topLevelFieldNumbers(bytes) {
  const numbers = []
  let offset = 0
  const readVarint = () => {
    let result = 0n
    let shift = 0n
    for (;;) {
      assert.ok(offset < bytes.length, 'truncated varint')
      const byte = bytes[offset]
      offset += 1
      result |= BigInt(byte & 0x7f) << shift
      if ((byte & 0x80) === 0) return result
      shift += 7n
      assert.ok(shift <= 63n, 'varint too long')
    }
  }
  while (offset < bytes.length) {
    const key = readVarint()
    numbers.push(Number(key >> 3n))
    const wireType = Number(key & 0x7n)
    if (wireType === 0) {
      readVarint()
    } else if (wireType === 1) {
      offset += 8
    } else if (wireType === 2) {
      const length = Number(readVarint())
      offset += length
    } else if (wireType === 5) {
      offset += 4
    } else {
      throw new Error(`unsupported protobuf wire type ${wireType}`)
    }
    assert.ok(offset <= bytes.length, 'truncated field')
  }
  return numbers
}

function assertUnknownWireTag(proto, vector) {
  const known = new Set(proto.type(vector.message).fieldsArray.map((field) => field.id))
  const unknown = topLevelFieldNumbers(Buffer.from(vector.hex, 'hex')).filter(
    (tag) => !known.has(tag),
  )
  assert.ok(unknown.length > 0, `${vector.id}: binary vector carries no unknown tag`)
}

// Compare the camelCase proto3-JSON expectation against a decodeJson object,
// whose keys use proto field names.
function assertSubset(actual, expected, path) {
  if (expected === null || typeof expected !== 'object') {
    assert.deepEqual(
      actual,
      expected,
      `${path}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
    )
    return
  }
  if (Array.isArray(expected)) {
    assert.ok(Array.isArray(actual), `${path} must be an array`)
    assert.equal(actual.length, expected.length, `${path} length`)
    expected.forEach((value, index) => assertSubset(actual[index], value, `${path}[${index}]`))
    return
  }
  assert.ok(actual && typeof actual === 'object', `${path} must be an object`)
  for (const [key, value] of Object.entries(expected)) {
    const field = snake(key)
    assert.ok(Object.hasOwn(actual, field), `${path}.${key} is missing from the decoded value`)
    assertSubset(actual[field], value, `${path}.${key}`)
  }
}

function exerciseVector(proto, vector) {
  switch (vector.kind) {
    case 'json-decode': {
      if (vector.id.includes('unknown-field') || vector.id.includes('retired-json-name')) {
        assert.equal(
          hasUnknownJsonField(proto, vector.message, vector.json),
          true,
          `${vector.id}: JSON vector carries no unknown field`,
        )
      }
      const bytes = proto.encodeJsonValue(vector.message, vector.json)
      assertSubset(proto.decodeJson(vector.message, bytes), vector.expect, vector.id)
      return
    }
    case 'binary-decode': {
      const bytes = Buffer.from(vector.hex, 'hex')
      if (vector.id.includes('unknown-tag') || vector.id.includes('retired-tag')) {
        assertUnknownWireTag(proto, vector)
      }
      assertSubset(proto.decodeJson(vector.message, bytes), vector.expect, vector.id)
      return
    }
    case 'json-reject-unknown-enum':
    case 'json-enum-number-validation': {
      // Both the enum validator and the encoder must reject the value instead
      // of silently rendering the zero enum.
      const problems = proto.unknownEnums(vector.message, vector.json)
      assert.ok(problems.length > 0, `${vector.id}: invalid enum value was not detected`)
      assert.throws(
        () => proto.encode(vector.message, vector.json),
        (error) => error instanceof PluginError && error.code === vector.errorCode,
        `${vector.id}: expected ${vector.errorCode}`,
      )
      return
    }
    case 'oneof-required': {
      // An unknown newer variant is ignored while decoding, so the reader must
      // require one known variant instead of accepting an empty payload.
      if (vector.id.includes('unknown-oneof-variant')) {
        assert.equal(
          hasUnknownJsonField(proto, vector.message, vector.json),
          true,
          `${vector.id}: oneof vector carries no unknown variant`,
        )
      }
      const bytes = proto.encodeJsonValue(vector.message, vector.json)
      const decoded = proto.decode(vector.message, bytes)
      assert.equal(
        proto.hasOneof(vector.message, decoded, 'payload'),
        false,
        `${vector.id}: an unknown variant must not populate payload`,
      )
      assert.throws(
        () => proto.requireOneof(vector.message, decoded, 'payload'),
        (error) => error instanceof PluginError && error.code === vector.errorCode,
        `${vector.id}: expected ${vector.errorCode}`,
      )
      return
    }
    case 'json-int64-string': {
      const bytes = proto.encodeJsonValue(vector.message, vector.json)
      const decoded = proto.decodeJson(vector.message, bytes)
      assertSubset(decoded, vector.expect, vector.id)
      // The internal representation must keep an unsafe 64-bit value as a
      // string rather than narrowing it to an inexact Number.
      const internal = proto.decode(vector.message, bytes)
      for (const [key, value] of Object.entries(vector.expect)) {
        if (typeof value !== 'string' || !/^-?[0-9]+$/.test(value) || value.length <= 15) continue
        const field = snake(key)
        assert.equal(
          typeof decoded[field],
          'string',
          `${vector.id}: ${key} must stay a decimal string`,
        )
        assert.equal(toBigInt(decoded[field]), BigInt(value), `${vector.id}: ${key} lost precision`)
        assert.equal(
          String(internal[field]),
          value,
          `${vector.id}: internal decode changed ${key}`,
        )
      }
      return
    }
    default:
      throw new Error(`${vector.id}: unsupported Node compatibility vector kind ${vector.kind}`)
  }
}

function runVectors(path, failures) {
  const data = JSON.parse(readFileSync(path, 'utf8'))
  assert.equal(data.schema, 'whalerein/proto-compat-vectors/v1')
  const proto = codec()
  let checked = 0
  let skipped = 0
  for (const vector of data.vectors) {
    if (!vector.languages.includes('node')) {
      skipped += 1
      continue
    }
    try {
      exerciseVector(proto, vector)
      checked += 1
    } catch (error) {
      failures.push(`${vector.id}: ${error.message}`)
    }
  }
  if (failures.length === 0) {
    assert.ok(checked > 0, 'no Node compatibility vectors were exercised')
    process.stdout.write(`node-compat-vectors-ok (${checked} checked, ${skipped} skipped)\n`)
  }
}

function attachmentMetadata(ownerNodeId, attachmentRef = 'occurrence-1') {
  return {
    session: { host_id: 'h', session_id: 's' },
    attachment_ref: attachmentRef,
    media_type: 'text/plain',
    name: 'note.txt',
    size: 4,
    policy: {
      max_total_bytes: 1048576,
      max_chunk_bytes: 65536,
      max_concurrent: 2,
      idle_timeout_ms: 30000,
      overall_timeout_ms: 120000,
    },
    expires_at_unix_ms: 1700000000000,
    object: {
      object: {
        object_id: '0123456789abcdef0123456789abcdef',
        owner_node_id: ownerNodeId,
        ciphertext_bytes: 20,
        sha256: new Uint8Array(32),
        expires_at_unix_ms: 1700000060000,
        purpose: 'PAYLOAD_PURPOSE_ATTACHMENT_PART',
      },
      key: new Uint8Array(32),
      nonce: new Uint8Array(7),
      plaintext_sha256: new Uint8Array(32),
      plaintext_bytes: 4,
    },
  }
}

const SHARED_ROUTING_ACCEPT = [
  'routing-1',
  'studio.example',
  'host_1',
  'team?mac',
  'team%20mac',
  'team&mac',
  'team;mac',
  'team@mac',
  'team=mac',
  'team~mac',
  'team!mac',
  'team,mac',
  'team(mac)',
  'team[mac]',
  'team{mac}',
  'a.',
  '.a',
  '...',
]

const SHARED_ROUTING_REJECT = [
  '',
  'routing|id',
  'routing/id',
  'routing#id',
  'routing+id',
  'routing*id',
  'routing\\id',
  '.',
  '..',
  'routing id',
  ' routing',
  'routing ',
  'routing\u0000id',
  'routing\nid',
  'routing\rid',
  'routing\tid',
  'routing\u007fid',
  'routingéid',
  'routing→id',
]

function runContracts(failures) {
  const checks = [
    ['protocol-window', () => {
      assert.deepEqual(
        { min: PROTOCOL_WINDOW.min, max: PROTOCOL_WINDOW.max },
        { min: 1, max: 1 },
        'PROTOCOL_WINDOW must equal WIRE.md 1..=1',
      )
      const surface = JSON.parse(
        readFileSync(resolve(root, 'proto/v1/compat/surface.json'), 'utf8'),
      )
      assert.deepEqual(
        { min: PROTOCOL_WINDOW.min, max: PROTOCOL_WINDOW.max },
        surface.protocolWindow,
        'PROTOCOL_WINDOW must match the golden compatibility surface',
      )
      const current = protocolVersionCompatibility(1)
      assert.equal(current.compatible, true, 'protocol 1 must be compatible')
      assert.equal(current.side, 'none', 'protocol 1 needs no upgrade side')
      const missing = protocolVersionCompatibility(0)
      assert.equal(missing.compatible, false, 'an omitted protocol version is not a wildcard')
      assert.equal(missing.side, 'peer', 'an omitted version requires the peer to upgrade')
      assert.match(missing.message, /upgrade the older peer/)
      assert.match(missing.message, /1\.\.=1/)
      const newer = protocolVersionCompatibility(2)
      assert.equal(newer.compatible, false, 'protocol 2 is outside the window')
      assert.equal(newer.side, 'local', 'a newer peer requires this client to upgrade')
      assert.match(newer.message, /upgrade this client/)
      assert.match(newer.message, /1\.\.=1/)
    }],
    ['attachment-ref-bound', () => {
      assert.equal(ID_LIMITS.attachment_ref.max, 2048, 'attachment_ref bound must match WIRE.md')
      assert.equal(validateId('attachment_ref', 'a'.repeat(2048)).ok, true)
      assert.equal(validateId('attachment_ref', 'a'.repeat(2049)).ok, false)
      // The bound is encoded bytes, so a multi-byte UTF-8 reference at the
      // byte limit stays valid and one byte over is rejected.
      assert.equal(validateId('attachment_ref', 'é'.repeat(1024)).ok, true)
      assert.equal(validateId('attachment_ref', 'é'.repeat(1025)).ok, false)
      assert.equal(validateId('attachment_ref', 'a|b').ok, false)
      assert.equal(validateId('attachment_ref', 'a\nb').ok, false)
      assert.equal(validateId('attachment_ref', 'a\u0085b').ok, false)
    }],
    ['routing-identifiers', () => {
      assert.equal(ID_LIMITS.host_id.max, 200)
      assert.equal(ID_LIMITS.device_id.max, 200)
      for (const kind of ['host_id', 'device_id']) {
        for (const value of SHARED_ROUTING_ACCEPT) {
          assert.equal(
            validateId(kind, value).ok,
            true,
            `${kind} must accept shared-contract value ${JSON.stringify(value)}`,
          )
        }
        for (const value of SHARED_ROUTING_REJECT) {
          assert.equal(
            validateId(kind, value).ok,
            false,
            `${kind} must reject contract-violating value ${JSON.stringify(value)}`,
          )
        }
        assert.equal(validateId(kind, 'r'.repeat(200)).ok, true, `${kind} accepts 200 bytes`)
        assert.equal(validateId(kind, 'r'.repeat(201)).ok, false, `${kind} rejects 201 bytes`)
      }
      // Only a Host id is embedded in the "host:<id>:<credential>" bearer.
      assert.equal(validateId('host_id', 'team:mac').ok, false, 'host_id rejects ":"')
      assert.equal(validateId('device_id', 'team:mac').ok, true, 'device_id allows ":"')
      // Opaque correlation ids keep the channel punctuation that routing ids
      // exclude.
      for (const value of ['req/1', 'req+1', 'req#1', 'req*1']) {
        assert.equal(validateId('request_id', value).ok, true, `request_id accepts ${value}`)
      }
      assert.throws(
        () => assertRequestIdentity({ request_id: 'req-1', host_id: 'routing/id' }),
        (error) => error.code === 'invalid_argument',
        'assertRequestIdentity must reject a host_id with a channel delimiter',
      )
      assert.throws(
        () => assertRequestIdentity({ request_id: 'req-1', device_id: 'routing#id' }),
        (error) => error.code === 'invalid_argument',
        'assertRequestIdentity must reject a device_id with a channel delimiter',
      )
      assert.equal(
        assertRequestIdentity({
          request_id: 'req-1',
          host_id: 'studio.mac',
          device_id: 'device:1',
        }).host_id,
        'studio.mac',
      )
    }],
    ['request-transport-enrollment-generation', () => {
      assert.deepEqual(
        validateRequestTransportMetadata({
          result_max_bytes: '16777216',
          grant_generation: '7',
          revocation_generation: '2',
          enrollment_generation: '3',
        }),
        {
          result_max_bytes: 16777216,
          grant_generation: 7,
          revocation_generation: 2,
          enrollment_generation: 3,
        },
        'request transport must retain all four documented values',
      )
      // Proto3 omits zero scalars; an absent revision still normalizes to zero.
      assert.deepEqual(
        validateRequestTransportMetadata({ result_max_bytes: '1' }),
        {
          result_max_bytes: 1,
          grant_generation: 0,
          revocation_generation: 0,
          enrollment_generation: 0,
        },
      )
      for (const invalid of ['9007199254740993', '-1', 'abc']) {
        assert.throws(
          () => validateRequestTransportMetadata({
            result_max_bytes: '1',
            enrollment_generation: invalid,
          }),
          (error) => error.code === 'invalid_argument',
          `enrollment_generation ${invalid} must be rejected, not clamped`,
        )
      }
    }],
    ['notice-categories', () => {
      const descriptor = JSON.parse(
        readFileSync(resolve(root, 'proto/v1/bindings/js/whalerein.json'), 'utf8'),
      )
      const enums = descriptor.nested.whalerein.nested.v1.nested
      const schemaCategories = Object.keys(enums.NoticeCategory.values)
        .filter((name) => name !== 'NOTICE_CATEGORY_UNSPECIFIED')
        .sort()
      const schemaStates = Object.keys(enums.NoticeState.values)
        .filter((name) => name !== 'NOTICE_STATE_UNSPECIFIED')
        .sort()
      assert.deepEqual(
        [...NOTICE_CATEGORIES].sort(),
        schemaCategories,
        'NOTICE_CATEGORIES must cover every known wire NoticeCategory',
      )
      assert.deepEqual(
        [...NOTICE_STATES].sort(),
        schemaStates,
        'NOTICE_STATES must cover every known wire NoticeState',
      )
      const unsupported = {
        category: 'NOTICE_CATEGORY_UNSUPPORTED_CONTENT',
        state: 'NOTICE_STATE_COMPLETED',
      }
      assert.equal(validateNotice(unsupported), unsupported)
      assert.throws(
        () => validateNotice({ category: 'NOTICE_CATEGORY_UNSPECIFIED', state: 'NOTICE_STATE_COMPLETED' }),
        (error) => error.code === 'invalid_argument',
      )
    }],
    ['attachment-owner-node-id', () => {
      // A full-size occurrence handle and a 128-byte owner still pass the
      // shared attachment validator.
      const valid = validateAttachmentMetadata(
        attachmentMetadata('a'.repeat(128), 'a'.repeat(2048)),
      )
      assert.equal(valid.object.object.owner_node_id, 'a'.repeat(128))
      assert.equal(valid.attachment_ref.length, 2048)
      for (const [label, owner] of [
        ['over the 128-byte bound', 'a'.repeat(129)],
        ['AAD separator', 'a|b'],
        ['non-ASCII', 'café'],
        ['space', 'a b'],
        ['control character', 'a\u0000b'],
        ['empty', ''],
      ]) {
        assert.throws(
          () => validateAttachmentMetadata(attachmentMetadata(owner)),
          (error) => error.code === 'invalid_argument',
          `owner_node_id with ${label} must be rejected`,
        )
      }
    }],
  ]
  for (const [name, check] of checks) {
    try {
      check()
    } catch (error) {
      failures.push(`${name}: ${error.message}`)
    }
  }
  if (failures.length === 0) {
    process.stdout.write(`contract-mirror-ok (${checks.length} checks)\n`)
  }
}

function main() {
  const argv = process.argv.slice(2)
  const failures = []
  if (argv[0] === '--vectors') {
    runVectors(argv[1] ?? resolve(root, 'proto/v1/compat/vectors.json'), failures)
  } else if (argv[0] === '--contracts') {
    runContracts(failures)
  } else {
    process.stderr.write('usage: node compat_peer.mjs --vectors [vectors.json] | --contracts\n')
    process.exit(2)
  }
  if (failures.length > 0) {
    for (const failure of failures) process.stderr.write(`- ${failure}\n`)
    process.exit(1)
  }
}

main()
