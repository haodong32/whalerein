package external

import "github.com/whalerein/whalerein/services/access/internal/store"

// Compile-time contract: the foreign-removal tombstone and target-bootstrap
// coverage methods are required on Store, not optional capabilities. A Store
// implementation that omits either method fails to compile, so the fence can
// no longer be silently skipped by a type assertion. Runtime tests exercise
// the behavior; these assertions keep every in-package implementation wired to
// the required contract.
var (
	_ Store = (*store.Store)(nil)
	_ Store = (*fakeStore)(nil)
	_ Store = (*hookStore)(nil)
)
