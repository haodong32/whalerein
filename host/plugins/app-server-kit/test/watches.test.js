import assert from 'node:assert/strict'
import { test } from 'node:test'

import { ERROR, createActivityBook, createWatchBook, defineProduct } from '../index.js'

const channel = {
  eventMethod: 'session.event',
  gapMethod: 'session.gap',
  channelOf: params => params.watch_id,
  sessionOf: params => params.session_id,
  seqOf: params => params.seq,
  gapParams: ({ channel: id, session, latestSeq, reason }) => ({
    watch_id: id, session_id: session, reason, latest_seq: latestSeq,
  }),
  eventParams: ({ channel: id, session, seq, event }) => ({ watch_id: id, session_id: session, seq, event }),
  eventSeq: event => (event.type === 'event' ? event.seq : undefined),
  snapshotSeq: snapshot => snapshot.cursor,
  trimSnapshot: snapshot => ({ ...snapshot, records: [], hasMore: true }),
}

const product = defineProduct({
  product: 'test',
  displayName: 'Test',
  projection: 'whalerein/app-server/v1',
  serverVersion: '0.1.0',
  watchChannel: channel,
  activityChannel: { method: 'session.activity' },
})

function client() {
  const abort = new AbortController()
  return {
    abort,
    signal: abort.signal,
    cleanups: new Set(),
    notices: [],
    notify(method, params, onWrite) {
      this.notices.push({ method, params })
      onWrite?.(1n)
    },
  }
}

test('registers client-scoped watches with cleanup, ownership and limits', () => {
  const first = client()
  const second = client()
  const closed = []
  const book = createWatchBook({ maxPerClient: 2, channel: product.watchChannel, onClose: entry => closed.push(entry.id) })
  const entry = book.open(first, { session_id: 's1', from_seq: 3, questions: true })
  assert.equal(book.count(first), 1)
  assert.equal(first.cleanups.has(entry.cleanup), true)
  assert.equal(entry.from_seq, 3)
  assert.equal(entry.questions, true)
  assert.equal(entry.ready, false)
  assert.equal(book.get(first, entry.id), entry)
  assert.equal(book.get(second, entry.id), undefined)
  assert.equal(book.forSession('s1').length, 1)
  book.open(first, { session_id: 's2' })
  assert.throws(() => book.open(first, { session_id: 's3' }), { code: ERROR.LIMIT_EXCEEDED })
  assert.equal(book.unwatch(second, entry.id), false)
  assert.equal(book.unwatch(first, entry.id), true)
  assert.deepEqual(closed, [entry.id])
  assert.equal(entry.signal.aborted, true)
  // Closing the client releases the remaining watch and its cleanup hook.
  const remaining = book.forSession('s1')
  assert.equal(remaining.length, 0)
  book.closeClient(first)
  assert.equal(book.count(first), 0)
  assert.throws(() => book.open(first, { session_id: '' }), { code: ERROR.INVALID_PARAMS })
  book.closeAll()
})

test('publishes opening snapshots with resume gaps, trimming and page budgets', () => {
  const book = createWatchBook({ maxPerClient: 2, pageBudget: 120, channel: product.watchChannel })
  // A client resuming from a cursor the opening snapshot cannot cover gets a gap.
  const resuming = client()
  const entry = book.open(resuming, { session_id: 's1', from_seq: 1 })
  entry.setSnapshot({ cursor: 2, records: [{ value: 1 }], hasMore: true })
  entry.questionChanged()
  assert.equal(entry.pendingQuestionChange, true)
  assert.equal(entry.publishSnapshot(), 'resume_unavailable')
  assert.deepEqual(resuming.notices[0].params, { watch_id: entry.id, session_id: 's1', reason: 'resume_unavailable', latest_seq: 2 })
  // Opening snapshots never carry records; history travels through pages.
  assert.deepEqual(resuming.notices[1].params, {
    watch_id: entry.id,
    session_id: 's1',
    seq: 2,
    event: { cursor: 2, records: [], hasMore: true },
  })
  // The deferred question change is flushed after the opening snapshot.
  assert.equal(resuming.notices[2].method, 'questions.changed')
  assert.deepEqual(resuming.notices[2].params, { watch_id: entry.id, session_id: 's1' })

  // A trimmed snapshot that still exceeds the page budget only signals a gap.
  const oversized = client()
  const large = book.open(oversized, { session_id: 's2' })
  large.setSnapshot({ cursor: 7, records: [], padding: 'x'.repeat(200) })
  assert.equal(large.publishSnapshot(), 'snapshot_too_large')
  assert.equal(oversized.notices.length, 1)
  assert.equal(oversized.notices[0].params.reason, 'snapshot_too_large')
  book.closeAll()
})

test('trims opening snapshots and publishes a small one without a gap', () => {
  const book = createWatchBook({ maxPerClient: 1, channel: product.watchChannel })
  const owner = client()
  const small = book.open(owner, { session_id: 's1' })
  small.setSnapshot({ cursor: 5, records: [{ value: 1 }], hasMore: false })
  assert.equal(small.publishSnapshot(), null)
  assert.equal(small.ready, true)
  assert.deepEqual(small.snapshot, { cursor: 5, records: [], hasMore: true })
  assert.equal(small.publishSnapshot(), null)
  book.closeAll()
})

test('publishes events, advances sequence numbers and gaps oversized frames', () => {
  const owner = client()
  const book = createWatchBook({ maxPerClient: 1, pageBudget: 200, channel: product.watchChannel })
  const entry = book.open(owner, { session_id: 's1' })
  entry.setSnapshot({ cursor: 1 })
  entry.publishSnapshot()
  assert.equal(entry.seq, 1)
  assert.equal(entry.publish({ type: 'event', seq: 4, data: 'ok' }), true)
  assert.equal(entry.seq, 4)
  const published = owner.notices.at(-1)
  assert.equal(published.method, 'session.event')
  assert.deepEqual(published.params, { watch_id: entry.id, session_id: 's1', seq: 4, event: { type: 'event', seq: 4, data: 'ok' } })
  assert.equal(entry.publish({ type: 'event', seq: 5, data: 'x'.repeat(300) }), false)
  assert.deepEqual(owner.notices.at(-1).params, { watch_id: entry.id, session_id: 's1', reason: 'event_too_large', latest_seq: 5 })
  // An event without a sequence keeps the previous cursor.
  assert.equal(entry.publish({ type: 'stream' }), true)
  assert.equal(entry.seq, 5)
  entry.gap('native_watch_closed')
  assert.deepEqual(owner.notices.at(-1).params, { watch_id: entry.id, session_id: 's1', reason: 'native_watch_closed', latest_seq: 5 })
  entry.close()
  assert.equal(entry.publish({ type: 'event', seq: 6 }), false)
  assert.throws(() => createWatchBook({ maxPerClient: 0 }), RangeError)
  assert.throws(() => createWatchBook({ onClose: 'nope' }), TypeError)
})

test('watch books without a channel still own lifecycle but refuse to publish', () => {
  const owner = client()
  const book = createWatchBook()
  const entry = book.open(owner, { session_id: 's1', questions: true })
  entry.setSnapshot({ cursor: 1 })
  assert.throws(() => entry.publishSnapshot(), /no channel/)
  assert.throws(() => entry.gap('overflow'), /no channel/)
  entry.questionChanged()
  assert.equal(entry.pendingQuestionChange, true)
  entry.flushQuestionChange()
  assert.equal(entry.pendingQuestionChange, false)
  assert.equal(owner.notices[0].method, 'questions.changed')
  // Not ready yet, so the fan-out is buffered until the opening snapshot.
  book.questionChanged('s1')
  assert.equal(entry.pendingQuestionChange, true)
  entry.flushQuestionChange()
  assert.equal(owner.notices.filter(notice => notice.method === 'questions.changed').length, 2)
  book.closeAll()
  assert.equal(book.channel, null)
})

test('activity book tracks subscriptions, fan-out and lazy listeners', () => {
  const first = client()
  const second = client()
  const events = []
  const book = createActivityBook({
    maxPerClient: 1,
    onActive: () => events.push('active'),
    onIdle: () => events.push('idle'),
  })
  assert.equal(book.size(), 0)
  const firstSubscription = book.subscribe(first)
  const { watch_id } = firstSubscription
  assert.deepEqual(events, ['active'])
  assert.equal(book.count(first), 1)
  assert.throws(() => book.subscribe(first), { code: ERROR.LIMIT_EXCEEDED })
  const secondSubscription = book.subscribe(second)
  assert.equal(book.broadcast({ session_id: 's1', kind: 'turn_started' }), 2)
  assert.deepEqual(first.notices.at(-1), {
    method: 'session.activity',
    params: { watch_id, session_id: 's1', kind: 'turn_started' },
  })
  first.abort.abort()
  assert.equal(book.broadcast({ session_id: 's1', kind: 'turn_ended' }), 1)
  assert.equal(book.unsubscribe(second, 'missing').ok, true)
  assert.equal(book.unsubscribe(second, secondSubscription.watch_id).ok, true)
  assert.deepEqual(events, ['active'])
  assert.equal(book.unsubscribe(first, firstSubscription.watch_id).ok, true)
  assert.deepEqual(events, ['active', 'idle'])
  // Subscribing again re-attaches the listener lazily.
  book.subscribe(second)
  assert.deepEqual(events, ['active', 'idle', 'active'])
  book.close()
  assert.equal(book.size(), 0)
  assert.deepEqual(events, ['active', 'idle', 'active', 'idle'])
  assert.throws(() => createActivityBook({ maxPerClient: 0 }), RangeError)
  assert.throws(() => createActivityBook({ method: '' }), TypeError)
  assert.throws(() => createActivityBook({ params: 'nope' }), TypeError)
  assert.throws(() => createActivityBook({ onActive: 'nope' }), TypeError)
  const book2 = createActivityBook()
  assert.throws(() => book2.unsubscribe(client(), undefined), { code: ERROR.INVALID_PARAMS })
})

test('refuses watch and activity subscriptions for an already-aborted client without leaking', () => {
  const disconnected = client()
  disconnected.abort.abort()

  const watchBook = createWatchBook({ maxPerClient: 2, channel: product.watchChannel })
  assert.throws(
    () => watchBook.open(disconnected, { session_id: 's1', questions: true }),
    { code: ERROR.UNAVAILABLE },
  )
  assert.equal(watchBook.count(disconnected), 0)
  assert.equal(watchBook.forSession('s1').length, 0)
  assert.equal(disconnected.cleanups.size, 0)

  let activated = 0
  const activityBook = createActivityBook({
    onActive: () => { activated += 1 },
  })
  assert.throws(() => activityBook.subscribe(disconnected), { code: ERROR.UNAVAILABLE })
  assert.equal(activityBook.count(disconnected), 0)
  assert.equal(activityBook.size(), 0)
  assert.equal(activated, 0)
  assert.equal(disconnected.cleanups.size, 0)
})
