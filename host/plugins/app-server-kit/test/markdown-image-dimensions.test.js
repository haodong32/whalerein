import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { deflateSync } from 'node:zlib'

import { createWorkspaceImageRegistry } from '../index.js'

// Real raster fixtures generated once with macOS `sips` from a synthetic PNG
// (12x8 landscape and 6x10 / 7x11 portrait). They are embedded so the tests stay
// hermetic on Linux CI. `sips` pads odd HEIC/AVIF dimensions to even coded
// dimensions and records the visible aperture in `clap` (the 7x11 fixtures have
// an 8x12 `ispe` plus a 7x11 `clap`), which is why both variants are kept.
const JPEG_LANDSCAPE_12x8 = Buffer.from(
  '/9j/4AAQSkZJRgABAQAASABIAAD/4QBMRXhpZgAATU0AKgAAAAgAAYdpAAQAAAABAAAAGgAAAAAAA6ABAAMAAAABAAEAAKACAAQAAAABAAAADKADAAQAAAABAAAACAAAAAD/7QA4UGhvdG9zaG9wIDMuMAA4QklNBAQAAAAAAAA4QklNBCUAAAAAABDUHYzZjwCyBOmACZjs+EJ+/8AAEQgACAAMAwEiAAIRAQMRAf/EAB8AAAEFAQEBAQEBAAAAAAAAAAABAgMEBQYHCAkKC//EALUQAAIBAwMCBAMFBQQEAAABfQECAwAEEQUSITFBBhNRYQcicRQygZGhCCNCscEVUtHwJDNicoIJChYXGBkaJSYnKCkqNDU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6g4SFhoeIiYqSk5SVlpeYmZqio6Slpqeoqaqys7S1tre4ubrCw8TFxsfIycrS09TV1tfY2drh4uPk5ebn6Onq8fLz9PX29/j5+v/EAB8BAAMBAQEBAQEBAQEAAAAAAAABAgMEBQYHCAkKC//EALURAAIBAgQEAwQHBQQEAAECdwABAgMRBAUhMQYSQVEHYXETIjKBCBRCkaGxwQkjM1LwFWJy0QoWJDThJfEXGBkaJicoKSo1Njc4OTpDREVGR0hJSlNUVVZXWFlaY2RlZmdoaWpzdHV2d3h5eoKDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uLj5OXm5+jp6vLz9PX29/j5+v/bAEMAAgICAgICAwICAwUDAwMFBgUFBQUGCAYGBgYGCAoICAgICAgKCgoKCgoKCgwMDAwMDA4ODg4ODw8PDw8PDw8PD//bAEMBAgICBAQEBwQEBxALCQsQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEP/dAAQAAf/aAAwDAQACEQMRAD8Azf2OZbj4dfB7xL8QbOEST+GNB1DVI0ZSQz2VrJOoIDISCU6Bl+o61wnwH8Jf8W1075PXt7CvS/gJ/wAmsfE//sTNe/8ATdPUXwH/AOSa6d+P8hXrqjFVHU6tJfde35s8x1bwULbNvz1t/lp6s//Z',
  'base64',
)
const JPEG_PORTRAIT_7x11 = Buffer.from(
  '/9j/4AAQSkZJRgABAQAASABIAAD/4QBMRXhpZgAATU0AKgAAAAgAAYdpAAQAAAABAAAAGgAAAAAAA6ABAAMAAAABAAEAAKACAAQAAAABAAAAB6ADAAQAAAABAAAACwAAAAD/7QA4UGhvdG9zaG9wIDMuMAA4QklNBAQAAAAAAAA4QklNBCUAAAAAABDUHYzZjwCyBOmACZjs+EJ+/8AAEQgACwAHAwEiAAIRAQMRAf/EAB8AAAEFAQEBAQEBAAAAAAAAAAABAgMEBQYHCAkKC//EALUQAAIBAwMCBAMFBQQEAAABfQECAwAEEQUSITFBBhNRYQcicRQygZGhCCNCscEVUtHwJDNicoIJChYXGBkaJSYnKCkqNDU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6g4SFhoeIiYqSk5SVlpeYmZqio6Slpqeoqaqys7S1tre4ubrCw8TFxsfIycrS09TV1tfY2drh4uPk5ebn6Onq8fLz9PX29/j5+v/EAB8BAAMBAQEBAQEBAQEAAAAAAAABAgMEBQYHCAkKC//EALURAAIBAgQEAwQHBQQEAAECdwABAgMRBAUhMQYSQVEHYXETIjKBCBRCkaGxwQkjM1LwFWJy0QoWJDThJfEXGBkaJicoKSo1Njc4OTpDREVGR0hJSlNUVVZXWFlaY2RlZmdoaWpzdHV2d3h5eoKDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uLj5OXm5+jp6vLz9PX29/j5+v/bAEMAAgICAgICAwICAwUDAwMFBgUFBQUGCAYGBgYGCAoICAgICAgKCgoKCgoKCgwMDAwMDA4ODg4ODw8PDw8PDw8PD//bAEMBAgICBAQEBwQEBxALCQsQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEP/dAAQAAf/aAAwDAQACEQMRAD8A6j/gnT4S/wCJTb/J/wAsD2/2a/Vr/hEv9j9K/JL4P+Jtb8A/sz+IvFnhK4FjqtjBZeTN5aS7PNu4In+SVWQ5RiOQeuRzivMf+Gtv2g/+hpH/AIAWP/xivi+NuOMxyzFRoYPCQqxcU7yqypu92rWVGpdaJ35lva2l3+zeFX0d824ty+eZYCvThCM3Bqble6jGV/djJWtJde5//9k=',
  'base64',
)
const GIF_LANDSCAPE_12x8 = Buffer.from(
  'R0lGODdhDAAIAOYAAAAAAPYBDPsGEQALFgUQGwgTHgoVIA4ZJBMeKRciLRkkLxwnMh4pNCEsNyMuOSYxPCk0Pys2QS45RDA7RjM+STVASzhDTjpFUD5JVENOWUdSXUtWYU9aZVFcZ1RfalZhbFlkb1tmcV5pdGBrdmNueWVwe2hzfmt2gW14g3B7hnJ9iHaBjHuGkX+KlYGMl4SPmoaRnImUn46ZpJOeqZijrp2os6KtuKaxvKq1wK+6xbS/yrnEz77J1MPO2cbR3MjT3svW4dDb5tXg69rl8N/q9eTv+ufy/en0/+z3AvH8B////wAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACH5BAQAAAAALAAAAAAMAAgAAAdcgAMNGSQvNz5GBRAbJwQPGiYxOEBIBxIcKQYRGygyOUFJCBQeKwcTHSozOkIBCRYgLAgVHys0O0MCCxgiLQoXISw1PESChC8MGCMuNj1FjpAxDhklMDc/R5qcMoEAOw==',
  'base64',
)
const GIF_PORTRAIT_7x11 = Buffer.from(
  'R0lGODdhBwALAOYAAAAAAPgDDgALFgUQGwoVIA8aJRQfKhkkLx4pNCEsNyMuOSYxPCgzPis2QS04QzA7RjI9SDVASzpFUD9KVUNOWUdSXUlUX0xXYk5ZZFFcZ1NeaVZhbFtmcWBrdmNueWVwe2hzfmp1gG55hHN+iXeCjXyHkoGMl4SPmoaRnImUn4uWoY6ZpJCbppOeqZWgq5ijrp2os6KtuKaxvKu2wa+6xbG8x7S/yrbBzLnEz77J1MPO2cbR3MjT3svW4c3Y49Db5tLd6Nbh7Nrl8N/q9eTv+un0/+75BPP+Cf///wAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACH5BAQAAAAALAAAAAAHAAsAAAdPgAIJFB4nMjsDCxUgKTM9BA0XIis0PwUPGSMtNkEGERskLzhCBxIcJTA5QwgTHSYxOkQKFB8oMjxFDBYhKjM+Rg4YIiw1QEcQGiMuN0EBgQA7',
  'base64',
)
const HEIC_LANDSCAPE_12x8 = Buffer.from(
  'AAAAJGZ0eXBoZWljAAAAAG1pZjFNaVBybWlhZk1pSEJoZWljAAABhm1ldGEAAAAAAAAAIWhkbHIAAAAAAAAAAHBpY3QAAAAAAAAAAAAAAAAAAAAAJGRpbmYAAAAcZHJlZgAAAAAAAAABAAAADHVybCAAAAABAAAADnBpdG0AAAAAAAEAAAAjaWluZgAAAAAAAQAAABVpbmZlAgAAAAABAABodmMxAAAAAOZpcHJwAAAAxWlwY28AAAATY29scm5jbHgAAgACAAaAAAAADGNsbGkAywBAAAAAFGlzcGUAAAAAAAAADAAAAAgAAAAJaXJvdAAAAAAQcGl4aQAAAAADCAgIAAAAcWh2Y0MBA3AAAACwAAAAAAAe8AD8/fj4AAALA6AAAQAXQAEMAf//A3AAAAMAsAAAAwAAAwAecCShAAEAI0IBAQNwAAADALAAAAMAAAMAHqAQIEHB3DuIeSRZVNwICBgCogABAAlEAcBhckIQFMkAAAAZaXBtYQAAAAAAAAABAAEGgQIDBYaEAAAAHmlsb2MAAAAARAAAAQABAAAAAQAAAboAAACBAAAAAW1kYXQAAAAAAAAAkQAAAH0oAa/gBuKkiKFGi/8eDf4FsMUukI+RVTxBPpNfTx6R2+5T/VVBgikttZf/9R7Mw7v8WwDLvYzXgmtIPz/+JagUyR3Qhp1L/B1GmAfxFXEuLyRDkNdfjO7DO6lMv+KC27muiOxGMZKWGkUdmHLf0u0d1f/4+f/3xFdbUgIXgA==',
  'base64',
)
const HEIC_PORTRAIT_6x10 = Buffer.from(
  'AAAAJGZ0eXBoZWljAAAAAG1pZjFNaVBybWlhZk1pSEJoZWljAAABhm1ldGEAAAAAAAAAIWhkbHIAAAAAAAAAAHBpY3QAAAAAAAAAAAAAAAAAAAAAJGRpbmYAAAAcZHJlZgAAAAAAAAABAAAADHVybCAAAAABAAAADnBpdG0AAAAAAAEAAAAjaWluZgAAAAAAAQAAABVpbmZlAgAAAAABAABodmMxAAAAAOZpcHJwAAAAxWlwY28AAAATY29scm5jbHgAAgACAAaAAAAADGNsbGkAywBAAAAAFGlzcGUAAAAAAAAABgAAAAoAAAAJaXJvdAAAAAAQcGl4aQAAAAADCAgIAAAAcWh2Y0MBA3AAAACwAAAAAAAe8AD8/fj4AAALA6AAAQAXQAEMAf//A3AAAAMAsAAAAwAAAwAecCShAAEAI0IBAQNwAAADALAAAAMAAAMAHqAQIEHB9DmIeSRZVNwICBgCogABAAlEAcBhckIQFMkAAAAZaXBtYQAAAAAAAAABAAEGgQIDBYaEAAAAHmlsb2MAAAAARAAAAQABAAAAAQAAAboAAABJAAAAAW1kYXQAAAAAAAAAWQAAAEUoAa/gGmErCMCXIpOR4L5GRB/NWhUbrr6elNpuA2j7vv9H0f/0OL7sZcmZdQ/oJXtCtBIUzebZzR//znJ/5jre/TIGKQw=',
  'base64',
)
const HEIC_CROPPED_PORTRAIT_7x11 = Buffer.from(
  'AAAAGGZ0eXBoZWljAAAAAGhlaWNtaWYxAAABr21ldGEAAAAAAAAAIWhkbHIAAAAAAAAAAHBpY3QAAAAAAAAAAAAAAAAAAAAAJGRpbmYAAAAcZHJlZgAAAAAAAAABAAAADHVybCAAAAABAAAADnBpdG0AAAAAAAEAAAAjaWluZgAAAAAAAQAAABVpbmZlAgAAAAABAABodmMxAAAAAQ9pcHJwAAAA7WlwY28AAAATY29scm5jbHgAAgACAAaAAAAADGNsbGkAywBAAAAAFGlzcGUAAAAAAAAACAAAAAwAAAAoY2xhcAAAAAcAAAABAAAACwAAAAH/wAAAAIAAAP/AAAAAgAAAAAAACWlyb3QAAAAAEHBpeGkAAAAAAwgICAAAAHFodmNDAQNwAAAAsAAAAAAAHvAA/P34+AAACwOgAAEAF0ABDAH//wNwAAADALAAAAMAAAMAHnAkoQABACNCAQEDcAAAAwCwAAADAAADAB6gECBBwew3iHkkWVTcCAgYAqIAAQAJRAHAYXJCEBTJAAAAGmlwbWEAAAAAAAAAAQABB4ECAwaHhIUAAAAeaWxvYwAAAABEAAABAAEAAAABAAAB1wAAAIcAAAABbWRhdAAAAAAAAACXAAAAgygBr+AP78UYkZUlT/kLhu0Ev3v4z7EaPXh+hCB0U/kpMZE1KCVhp0ByCwGgo+pzoL4qWTvTu1///l1MqqOk/jQt6//3eNWaRDAUmwa6OY0ZX+zsjryM2ZMU/5rXAKO5KBLTE6q4CCjMx1urhTdU2HbpUg7Cfk/5qCb/42aql1//+Tf4',
  'base64',
)
const AVIF_LANDSCAPE_12x8 = Buffer.from(
  'AAAAIGZ0eXBhdmlmAAAAAE1pUHJhdmlmbWlhZm1pZjEAAAEhbWV0YQAAAAAAAAAhaGRscgAAAAAAAAAAcGljdAAAAAAAAAAAAAAAAAAAAAAkZGluZgAAABxkcmVmAAAAAAAAAAEAAAAMdXJsIAAAAAEAAAAOcGl0bQAAAAAAAQAAACNpaW5mAAAAAAABAAAAFWluZmUCAAAAAAEAAGF2MDEAAAAAgWlwcnAAAABgaXBjbwAAABNjb2xybmNseAACAAIABoAAAAAMY2xsaQDLAEAAAAAUaXNwZQAAAAAAAAAMAAAACAAAAAlpcm90AAAAABBwaXhpAAAAAAMICAgAAAAMYXYxQ4EADAAAAAAZaXBtYQAAAAAAAAABAAEGgQIDBYaEAAAAHmlsb2MAAAAARAAAAQABAAAAAQAAAVEAAABhAAAAAW1kYXQAAAAAAAAAcRIACgwAAAABlfP/4ECAgaEyTxABkgAIIIIowP+HQeZSurORVPaJctCo2wiENPIhEDs5CEk0akzgyWREQYVGz3MiLkfXWUIt2ThTTHNgKqm59GTnnB1ncloANgHMrj7v2YA=',
  'base64',
)
const AVIF_PORTRAIT_6x10 = Buffer.from(
  'AAAAIGZ0eXBhdmlmAAAAAE1pUHJhdmlmbWlhZm1pZjEAAAEhbWV0YQAAAAAAAAAhaGRscgAAAAAAAAAAcGljdAAAAAAAAAAAAAAAAAAAAAAkZGluZgAAABxkcmVmAAAAAAAAAAEAAAAMdXJsIAAAAAEAAAAOcGl0bQAAAAAAAQAAACNpaW5mAAAAAAABAAAAFWluZmUCAAAAAAEAAGF2MDEAAAAAgWlwcnAAAABgaXBjbwAAABNjb2xybmNseAACAAIABoAAAAAMY2xsaQDLAEAAAAAUaXNwZQAAAAAAAAAGAAAACgAAAAlpcm90AAAAABBwaXhpAAAAAAMICAgAAAAMYXYxQ4EADAAAAAAZaXBtYQAAAAAAAAABAAEGgQIDBYaEAAAAHmlsb2MAAAAARAAAAQABAAAAAQAAAVEAAAAxAAAAAW1kYXQAAAAAAAAAQRIACgwAAAABHZP/4ECAgaEyHxABkgAIIIIgpVH5U41CmSPzNtlQ1YxvY4nqduJmfnQ=',
  'base64',
)

const PNG_SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a])
const CRC_TABLE = (() => {
  const table = new Uint32Array(256)
  for (let n = 0; n < 256; n += 1) {
    let c = n
    for (let k = 0; k < 8; k += 1) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1
    table[n] = c >>> 0
  }
  return table
})()

function crc32(buffer) {
  let crc = 0xffffffff
  for (const byte of buffer) crc = CRC_TABLE[(crc ^ byte) & 0xff] ^ (crc >>> 8)
  return (crc ^ 0xffffffff) >>> 0
}

function u16le(value) {
  const buffer = Buffer.alloc(2)
  buffer.writeUInt16LE(value)
  return buffer
}

function u32le(value) {
  const buffer = Buffer.alloc(4)
  buffer.writeUInt32LE(value >>> 0)
  return buffer
}

function u32be(value) {
  const buffer = Buffer.alloc(4)
  buffer.writeUInt32BE(value >>> 0)
  return buffer
}

function pngChunk(type, data) {
  const typeBuffer = Buffer.from(type, 'ascii')
  return Buffer.concat([u32be(data.length), typeBuffer, data, u32be(crc32(Buffer.concat([typeBuffer, data])))])
}

/** Builds a real, decodable RGB PNG of the requested size. */
function makePng(width, height) {
  const rowBytes = 1 + width * 3
  const raw = Buffer.alloc(rowBytes * height)
  for (let y = 0; y < height; y += 1) {
    const base = y * rowBytes
    raw[base] = 0
    for (let x = 0; x < width; x += 1) {
      const offset = base + 1 + x * 3
      raw[offset] = (x * 11 + y * 5) & 0xff
      raw[offset + 1] = (x * 7 + y * 13) & 0xff
      raw[offset + 2] = (x * 3 + y * 17) & 0xff
    }
  }
  const ihdr = Buffer.concat([u32be(width), u32be(height), Buffer.from([8, 2, 0, 0, 0])])
  return Buffer.concat([
    PNG_SIGNATURE,
    pngChunk('IHDR', ihdr),
    pngChunk('IDAT', deflateSync(raw)),
    pngChunk('IEND', Buffer.alloc(0)),
  ])
}

function webpChunk(fourcc, payload) {
  return Buffer.concat([Buffer.from(fourcc, 'ascii'), u32le(payload.length), payload])
}

function riffWebp(...chunks) {
  const body = Buffer.concat([Buffer.from('WEBP', 'ascii'), ...chunks])
  return Buffer.concat([Buffer.from('RIFF', 'ascii'), u32le(body.length), body])
}

/** Spec-shaped lossy VP8 header fixture (key frame start code + 14-bit dimensions). */
function webpVp8(width, height) {
  const payload = Buffer.alloc(10)
  payload[0] = 0x10
  payload[3] = 0x9d
  payload[4] = 0x01
  payload[5] = 0x2a
  payload.writeUInt16LE(width, 6)
  payload.writeUInt16LE(height, 8)
  return riffWebp(webpChunk('VP8 ', payload))
}

/** Spec-shaped lossless VP8L header fixture (signature byte + packed 14-bit dimensions). */
function webpVp8l(width, height) {
  const payload = Buffer.alloc(5)
  payload[0] = 0x2f
  payload.writeUInt32LE(((width - 1) | ((height - 1) << 14)) >>> 0, 1)
  return riffWebp(webpChunk('VP8L', payload))
}

/** Spec-shaped extended VP8X canvas header fixture (24-bit canvas dimensions minus one). */
function webpVp8x(width, height) {
  const payload = Buffer.alloc(10)
  payload[4] = (width - 1) & 0xff
  payload[5] = ((width - 1) >> 8) & 0xff
  payload[6] = ((width - 1) >> 16) & 0xff
  payload[7] = (height - 1) & 0xff
  payload[8] = ((height - 1) >> 8) & 0xff
  payload[9] = ((height - 1) >> 16) & 0xff
  return riffWebp(webpChunk('VP8X', payload))
}

/** Structurally valid JPEG marker stream with optional APPn padding before SOF. */
function makeJpegWithMetadata(width, height, padBytes, sofMarker = 0xc0) {
  const parts = [Buffer.from([0xff, 0xd8])]
  let remaining = padBytes
  let marker = 0xe1
  while (remaining > 0) {
    const payloadLength = Math.min(remaining, 60000)
    const segmentLength = payloadLength + 2
    const header = Buffer.from([0xff, marker, segmentLength >> 8, segmentLength & 0xff])
    parts.push(header, Buffer.alloc(payloadLength, 0x5a))
    remaining -= payloadLength
    marker = marker === 0xe1 ? 0xe2 : 0xe1
  }
  parts.push(makeJpegSofSegment(width, height, sofMarker), Buffer.from([0xff, 0xd9]))
  return Buffer.concat(parts)
}

function makeJpegSofSegment(width, height, sofMarker = 0xc0) {
  const sof = Buffer.alloc(19)
  sof[0] = 0xff
  sof[1] = sofMarker
  sof.writeUInt16BE(17, 2)
  sof[4] = 8
  sof.writeUInt16BE(height, 5)
  sof.writeUInt16BE(width, 7)
  sof[9] = 3
  sof.set([1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1], 10)
  return sof
}

function corruptPngHeader() {
  // Valid PNG signature and IHDR chunk type, truncated before width/height.
  return Buffer.from('89504e470d0a1a0a0000000d49484452', 'hex')
}

function zeroWidthPng() {
  return Buffer.concat([
    PNG_SIGNATURE,
    u32be(13),
    Buffer.from('IHDR', 'ascii'),
    u32be(0),
    u32be(10),
    Buffer.from([8, 2, 0, 0, 0]),
    Buffer.alloc(4),
  ])
}

function corruptGifHeader() {
  // GIF89a header with an invalid zero logical screen width.
  return Buffer.concat([Buffer.from('GIF89a', 'ascii'), Buffer.alloc(6)])
}

function corruptWebpHeader() {
  const payload = Buffer.alloc(14)
  payload[3] = 0x9d
  payload[4] = 0x01
  return riffWebp(webpChunk('VP8 ', payload))
}

function corruptHeicHeader() {
  // ftyp advertising HEIC without any meta/iprp/ispe metadata.
  const ftypPayload = Buffer.concat([Buffer.from('heic', 'ascii'), Buffer.alloc(4), Buffer.from('mif1heic', 'ascii')])
  return Buffer.concat([u32be(8 + ftypPayload.length), Buffer.from('ftyp', 'ascii'), ftypPayload])
}

function isoBox(type, payload, { large = false, toEnd = false } = {}) {
  const typeBuffer = Buffer.from(type, 'ascii')
  if (toEnd) return Buffer.concat([Buffer.alloc(4), typeBuffer, payload])
  if (large) {
    const header = Buffer.alloc(16)
    header.writeUInt32BE(1, 0)
    typeBuffer.copy(header, 4)
    header.writeBigUInt64BE(BigInt(payload.length + 16), 8)
    return Buffer.concat([header, payload])
  }
  return Buffer.concat([u32be(payload.length + 8), typeBuffer, payload])
}

function isoFullBox(type, version, flags, payload, options) {
  const header = Buffer.from([version, (flags >> 16) & 0xff, (flags >> 8) & 0xff, flags & 0xff])
  return isoBox(type, Buffer.concat([header, payload]), options)
}

/**
 * Synthetic HEIF still image using 64-bit `meta` size, `size==0` last `ipco`,
 * 32-bit primary item id (pitm v1), and wide 2-byte ipma associations (flags 1).
 */
function makeWideHeifHeader(width, height) {
  const itemId = 0x01020304
  const association = value => {
    const buffer = Buffer.alloc(2)
    buffer.writeUInt16BE(value)
    return buffer
  }
  // Property 1 is a thumbnail; only property 2 (the primary item's) is reported.
  const thumbnailIspe = isoFullBox('ispe', 0, 0, Buffer.concat([u32be(32), u32be(32)]))
  const primaryIspe = isoFullBox('ispe', 0, 0, Buffer.concat([u32be(width), u32be(height)]))
  const ipma = isoFullBox('ipma', 1, 1, Buffer.concat([
    u32be(2),
    u32be(2), Buffer.from([1]), association(0x8001),
    u32be(itemId), Buffer.from([1]), association(0x8002),
  ]))
  const ipco = isoBox('ipco', Buffer.concat([thumbnailIspe, primaryIspe]), { toEnd: true })
  const iprp = isoBox('iprp', Buffer.concat([ipma, ipco]))
  const pitm = isoFullBox('pitm', 1, 0, u32be(itemId))
  const meta = isoFullBox('meta', 0, 0, Buffer.concat([pitm, iprp]), { large: true })
  const ftypPayload = Buffer.concat([Buffer.from('heic', 'ascii'), Buffer.alloc(4), Buffer.from('mif1heic', 'ascii')])
  const ftyp = isoBox('ftyp', ftypPayload)
  return Buffer.concat([ftyp, meta])
}

function withWorkspace(files) {
  const workspace = mkdtempSync(join(tmpdir(), 'wr-kit-dims-'))
  for (const [name, bytes] of Object.entries(files)) writeFileSync(join(workspace, name), bytes)
  return workspace
}

async function promoteFiles(files, sessionId = 'sess-dims', { workspace, registry } = {}) {
  const root = workspace ?? withWorkspace(files)
  const own = workspace === undefined
  if (workspace !== undefined) {
    for (const [name, bytes] of Object.entries(files)) writeFileSync(join(root, name), bytes)
  }
  const lines = Object.keys(files).map(name => `![${name.replace(/\.[^.]+$/, '')}](./${name})`)
  const body = lines.join('\n\n')
  const message = {
    message_id: 'm-dims',
    role: 'assistant',
    text: body,
    blocks: [{ type: 'text', text: body }],
  }
  const activeRegistry = registry ?? createWorkspaceImageRegistry()
  try {
    const [promoted] = await activeRegistry.promoteMessages([message], sessionId, root)
    const attachments = promoted.blocks.filter(block => block.type === 'attachment')
    const byName = new Map(attachments.map(attachment => [attachment.name, attachment]))
    return { root, promoted, attachments, byName }
  } finally {
    if (own) rmSync(root, { recursive: true, force: true })
  }
}

test('promoted non-square PNG images carry their intrinsic dimensions in native', async () => {
  // Real encoded rasters: 120x80 landscape and 9x19 portrait, plus a 1x1 boundary.
  const { byName } = await promoteFiles({
    'landscape.png': makePng(120, 80),
    'portrait.png': makePng(9, 19),
    'square.png': makePng(1, 1),
  })
  for (const [name, width, height] of [
    ['landscape', 120, 80],
    ['portrait', 9, 19],
    ['square', 1, 1],
  ]) {
    const native = byName.get(name)?.native
    assert.ok(native, `missing promoted attachment for ${name}`)
    assert.equal(native.media_type, 'image/png')
    assert.equal(native.width, width, `${name} native.width`)
    assert.equal(native.height, height, `${name} native.height`)
  }
})

test('promoted real JPEG and GIF images carry intrinsic dimensions for landscape and portrait', async () => {
  const { attachments: promotedAttachments } = await promoteFiles({
    'landscape.jpg': JPEG_LANDSCAPE_12x8,
    'portrait.jpeg': JPEG_PORTRAIT_7x11,
    'landscape.gif': GIF_LANDSCAPE_12x8,
    'portrait.gif': GIF_PORTRAIT_7x11,
  })
  for (const [name, mediaType, width, height] of [
    ['landscape', 'image/jpeg', 12, 8],
    ['portrait', 'image/jpeg', 7, 11],
    ['landscape', 'image/gif', 12, 8],
    ['portrait', 'image/gif', 7, 11],
  ]) {
    // Alt texts collide between formats; inspect the full promoted attachment list.
    const attachments = promotedAttachments.filter(a => a.native.media_type === mediaType)
    assert.equal(attachments.length, 2, `expected both ${mediaType} fixtures`)
    const match = attachments.find(a => (a.name === 'landscape') === (name === 'landscape'))
    assert.ok(match, `missing ${mediaType} ${name}`)
    assert.equal(match.native.width, width, `${mediaType} ${name} native.width`)
    assert.equal(match.native.height, height, `${mediaType} ${name} native.height`)
  }
})

test('promoted WebP images carry VP8, VP8L, and VP8X canvas dimensions', async () => {
  const { byName } = await promoteFiles({
    'lossy.webp': webpVp8(12, 8),
    'lossless.webp': webpVp8l(7, 11),
    'extended.webp': webpVp8x(1200, 800),
  })
  for (const [name, width, height] of [
    ['lossy', 12, 8],
    ['lossless', 7, 11],
    ['extended', 1200, 800],
  ]) {
    const native = byName.get(name)?.native
    assert.ok(native, `missing promoted attachment for ${name}`)
    assert.equal(native.media_type, 'image/webp')
    assert.equal(native.width, width, `${name} native.width`)
    assert.equal(native.height, height, `${name} native.height`)
  }
})

test('promoted HEIC and AVIF images carry visible dimensions and AVIF is labelled image/avif', async () => {
  const { byName } = await promoteFiles({
    'heic-landscape.heic': HEIC_LANDSCAPE_12x8,
    'heic-portrait.heic': HEIC_PORTRAIT_6x10,
    'avif-landscape.avif': AVIF_LANDSCAPE_12x8,
    'avif-portrait.avif': AVIF_PORTRAIT_6x10,
  })
  for (const [name, mediaType, width, height] of [
    ['heic-landscape', 'image/heic', 12, 8],
    ['heic-portrait', 'image/heic', 6, 10],
    ['avif-landscape', 'image/avif', 12, 8],
    ['avif-portrait', 'image/avif', 6, 10],
  ]) {
    const native = byName.get(name)?.native
    assert.ok(native, `missing promoted attachment for ${name}`)
    assert.equal(native.media_type, mediaType, `${name} media_type`)
    assert.equal(native.width, width, `${name} native.width`)
    assert.equal(native.height, height, `${name} native.height`)
  }
})

test('HEIC/AVIF clean aperture and rotation determine the visible intrinsic dimensions', async () => {
  // 7x11 source encoded as 8x12 coded HEIF + 7x11 clap clean aperture.
  const { byName } = await promoteFiles({
    'cropped.heic': HEIC_CROPPED_PORTRAIT_7x11,
  })
  assert.equal(byName.get('cropped').native.width, 7)
  assert.equal(byName.get('cropped').native.height, 11)

  // Rotation by 90 degrees swaps the coded 12x8 canvas to an 8x12 portrait.
  const rotated = Buffer.from(HEIC_LANDSCAPE_12x8)
  const irotOffset = rotated.indexOf(Buffer.from('irot', 'ascii'))
  assert.ok(irotOffset > 0)
  rotated[irotOffset + 4] = 1
  const { byName: rotatedByName } = await promoteFiles({ 'rotated.heic': rotated })
  assert.equal(rotatedByName.get('rotated').native.width, 8)
  assert.equal(rotatedByName.get('rotated').native.height, 12)

  // A clean aperture larger than the coded canvas is invalid metadata: omit dims.
  const invalidClap = Buffer.from(HEIC_CROPPED_PORTRAIT_7x11)
  const clapOffset = invalidClap.indexOf(Buffer.from('clap', 'ascii'))
  assert.ok(clapOffset > 0)
  invalidClap.writeInt32BE(13, clapOffset + 4)
  const { byName: invalidByName } = await promoteFiles({ 'invalid-clap.heic': invalidClap })
  assert.equal(Object.hasOwn(invalidByName.get('invalid-clap').native, 'width'), false)
  assert.equal(Object.hasOwn(invalidByName.get('invalid-clap').native, 'height'), false)
})

test('HEIF primary-item resolution supports 64-bit boxes, size-zero containers, and wide ipma entries', async () => {
  const { byName } = await promoteFiles({ 'wide.heic': makeWideHeifHeader(96, 64) })
  const native = byName.get('wide').native
  assert.equal(native.media_type, 'image/heic')
  assert.equal(native.width, 96)
  assert.equal(native.height, 64)
})

test('generic mif1/msf1 majors with compatible avif are AVIF, and absurd dimensions are omitted', async () => {
  // Real AVIF fixture: major brand changed to generic mif1, compatible list keeps avif.
  const genericAvif = Buffer.from(AVIF_LANDSCAPE_12x8)
  genericAvif.write('mif1', 8, 'ascii')
  // Real HEIC fixture with major mif1 and no avif compatible brand stays HEIC.
  const genericHeic = Buffer.from(HEIC_LANDSCAPE_12x8)
  genericHeic.write('mif1', 8, 'ascii')
  const { byName } = await promoteFiles({
    'generic-avif.avif': genericAvif,
    'generic-heic.heic': genericHeic,
    'absurd.heic': makeWideHeifHeader(0xffffffff, 64),
  })
  const avif = byName.get('generic-avif').native
  assert.equal(avif.media_type, 'image/avif')
  assert.equal(avif.width, 12)
  assert.equal(avif.height, 8)
  const heic = byName.get('generic-heic').native
  assert.equal(heic.media_type, 'image/heic')
  assert.equal(heic.width, 12)
  assert.equal(heic.height, 8)
  const absurd = byName.get('absurd').native
  assert.equal(absurd.media_type, 'image/heic')
  assert.equal(Object.hasOwn(absurd, 'width'), false)
  assert.equal(Object.hasOwn(absurd, 'height'), false)
})

test('JPEG marker scanning skips fill bytes and standalone markers and rejects unknown WebP chunks', async () => {
  // SOI, one fill byte plus TEM (0x01), then SOF0 and EOI.
  const markerHeavy = Buffer.concat([
    Buffer.from([0xff, 0xd8, 0xff, 0xff, 0x01]),
    makeJpegSofSegment(44, 33, 0xc0),
    Buffer.from([0xff, 0xd9]),
  ])
  const { byName } = await promoteFiles({
    'markers.jpg': markerHeavy,
    'unknown.webp': riffWebp(webpChunk('ICCP', Buffer.alloc(12))),
  })
  assert.equal(byName.get('markers').native.width, 44)
  assert.equal(byName.get('markers').native.height, 33)
  const webp = byName.get('unknown').native
  assert.equal(webp.media_type, 'image/webp')
  assert.equal(Object.hasOwn(webp, 'width'), false)
  assert.equal(Object.hasOwn(webp, 'height'), false)
})

test('JPEG dimensions are found beyond a 64 KiB EXIF/ICC prefix but bounded to the header window', async () => {
  // SOF sits behind 70 KB of APPn metadata: beyond one stream chunk, inside the header window.
  const { byName } = await promoteFiles({
    'metadata-heavy.jpg': makeJpegWithMetadata(640, 480, 70000),
    'progressive.jpg': makeJpegWithMetadata(320, 200, 0, 0xc2),
  })
  assert.equal(byName.get('metadata-heavy').native.width, 640)
  assert.equal(byName.get('metadata-heavy').native.height, 480)
  assert.equal(byName.get('progressive').native.width, 320)
  assert.equal(byName.get('progressive').native.height, 200)

  // SOF behind 600 KB of APPn metadata is outside the bounded inspect prefix: omit, never guess.
  const { byName: boundedByName } = await promoteFiles({
    'metadata-huge.jpg': makeJpegWithMetadata(640, 480, 600000),
  })
  const native = boundedByName.get('metadata-huge').native
  assert.equal(native.media_type, 'image/jpeg')
  assert.equal(Object.hasOwn(native, 'width'), false)
  assert.equal(Object.hasOwn(native, 'height'), false)
})

test('corrupt or dimension-less raster headers still promote but omit width and height', async () => {
  const { byName, attachments: promotedAttachments } = await promoteFiles({
    'corrupt.png': corruptPngHeader(),
    'zero-width.png': zeroWidthPng(),
    'corrupt.gif': corruptGifHeader(),
    'corrupt.jpg': Buffer.from('ffd8ffe000104a46494600010100000100010000ffd9', 'hex'),
    'corrupt.webp': corruptWebpHeader(),
    'corrupt.heic': corruptHeicHeader(),
  })
  // PNG, GIF, JPEG, WebP and HEIC share the alt name "corrupt"; inspect all of them.
  const corrupt = promotedAttachments.filter(attachment => attachment.name === 'corrupt')
  assert.equal(corrupt.length, 5)
  assert.deepEqual(
    corrupt.map(attachment => attachment.native.media_type).sort(),
    ['image/gif', 'image/heic', 'image/jpeg', 'image/png', 'image/webp'],
  )
  for (const attachment of [...corrupt, byName.get('zero-width')]) {
    assert.equal(Object.hasOwn(attachment.native, 'width'), false, `${attachment.media_type} must omit width`)
    assert.equal(Object.hasOwn(attachment.native, 'height'), false, `${attachment.media_type} must omit height`)
  }
})

test('intrinsic dimensions participate in the digest cache and refresh when the file changes', async () => {
  const workspace = withWorkspace({ 'chart.png': makePng(120, 80) })
  const registry = createWorkspaceImageRegistry()
  try {
    const { byName } = await promoteFiles({ 'chart.png': makePng(120, 80) }, 'sess-cache', { workspace, registry })
    assert.equal(byName.get('chart').native.width, 120)
    assert.equal(byName.get('chart').native.height, 80)

    // Second promotion hits digestCache; it must replay the cached dimensions.
    const [second] = await registry.promoteMessages([{
      message_id: 'm-cache-2',
      role: 'assistant',
      text: '![chart](./chart.png)',
      blocks: [{ type: 'text', text: '![chart](./chart.png)' }],
    }], 'sess-cache', workspace)
    assert.equal(second.blocks[0].native.width, 120)
    assert.equal(second.blocks[0].native.height, 80)

    // Replacing the file invalidates the cache entry and reports the new intrinsic size.
    writeFileSync(join(workspace, 'chart.png'), makePng(30, 10))
    const [third] = await registry.promoteMessages([{
      message_id: 'm-cache-3',
      role: 'assistant',
      text: '![chart](./chart.png)',
      blocks: [{ type: 'text', text: '![chart](./chart.png)' }],
    }], 'sess-cache', workspace)
    assert.equal(third.blocks[0].native.width, 30)
    assert.equal(third.blocks[0].native.height, 10)
  } finally {
    rmSync(workspace, { recursive: true, force: true })
  }
})
