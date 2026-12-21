/**
 * Forward a combined signal to the downstream local handler so it observes
 * both the caller's abort and the broker giving up. The caller's own signal is
 * put back only once that handler settles: returning early from a broker hook
 * (for example when a remote answer wins) must not stop the still-running
 * local handler from observing the forwarded abort. A later layer that already
 * replaced `request.signal` keeps its replacement.
 */
export function combineAndRestore(request, signal, localSignal) {
  const combined = signal ? AbortSignal.any([signal, localSignal]) : localSignal
  request.signal = combined
  return {
    signal: combined,
    restore() {
      if (request.signal === combined) request.signal = signal
    },
  }
}
