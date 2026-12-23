// SPDX-License-Identifier: Apache-2.0

package main

import (
	"context"
	"sync"
)

// sourceLocks is one lock per source id, for work on one source that may take seconds, such
// as closing a recording on a slow disk: the other sources go on meanwhile. A lock exists
// only while somebody holds it or waits for it. The zero value is ready to use.
type sourceLocks struct {
	mu    sync.Mutex
	locks map[string]*sourceLock
}

type sourceLock struct {
	held  chan struct{} // holds one value while locked
	users int           // holding or waiting; guarded by sourceLocks.mu
}

// lock waits for the lock of id. ok is false when ctx ended first: a caller that has left
// must not keep waiting behind a disk that hangs.
func (l *sourceLocks) lock(ctx context.Context, id string) (unlock func(), ok bool) {
	l.mu.Lock()
	s := l.locks[id]
	if s == nil {
		s = &sourceLock{held: make(chan struct{}, 1)}
		if l.locks == nil {
			l.locks = map[string]*sourceLock{}
		}
		l.locks[id] = s
	}
	s.users++
	l.mu.Unlock()
	leave := func() {
		l.mu.Lock()
		defer l.mu.Unlock()
		if s.users--; s.users == 0 {
			delete(l.locks, id)
		}
	}
	select {
	case s.held <- struct{}{}:
		return func() { <-s.held; leave() }, true
	case <-ctx.Done():
		leave()
		return nil, false
	}
}
