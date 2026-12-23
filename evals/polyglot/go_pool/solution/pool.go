// Package pool runs work in parallel and retries it.
package pool

import (
	"context"
	"fmt"
	"sync"
)

// Map calls fn for every item, with at most limit calls at once.
func Map[T, R any](ctx context.Context, limit int, items []T, fn func(context.Context, T) (R, error)) ([]R, error) {
	if limit < 1 {
		limit = 1
	}
	inner, cancel := context.WithCancel(ctx)
	defer cancel()

	var (
		wg       sync.WaitGroup
		mu       sync.Mutex
		next     int
		done     int
		firstErr error
	)
	results := make([]R, len(items))
	take := func() (int, bool) {
		mu.Lock()
		defer mu.Unlock()
		if next == len(items) || firstErr != nil || inner.Err() != nil {
			return 0, false
		}
		next++
		return next - 1, true
	}
	work := func() {
		defer wg.Done()
		for {
			i, ok := take()
			if !ok {
				return
			}
			result, err := call(inner, items[i], fn)
			mu.Lock()
			if err == nil {
				results[i] = result
				done++
			} else if firstErr == nil && ctx.Err() == nil {
				firstErr = fmt.Errorf("item %d: %w", i, err)
				cancel()
			}
			mu.Unlock()
		}
	}
	for i := 0; i < limit && i < len(items); i++ {
		wg.Add(1)
		go work()
	}
	wg.Wait()
	if firstErr != nil {
		return nil, firstErr
	}
	if done < len(items) {
		return nil, ctx.Err()
	}
	return results, nil
}

func call[T, R any](ctx context.Context, item T, fn func(context.Context, T) (R, error)) (result R, err error) {
	defer func() {
		if p := recover(); p != nil {
			err = fmt.Errorf("panic: %v", p)
		}
	}()
	return fn(ctx, item)
}
