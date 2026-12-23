// Package pool runs work in parallel and retries it.
package pool

import (
	"context"
	"sync"
)

// Map calls fn for every item, with at most limit calls at once.
func Map[T, R any](ctx context.Context, limit int, items []T, fn func(context.Context, T) (R, error)) ([]R, error) {
	var (
		wg       sync.WaitGroup
		results  []R
		firstErr error
	)
	slots := make(chan struct{}, limit)
	for _, item := range items {
		wg.Add(1)
		slots <- struct{}{}
		go func(item T) {
			defer wg.Done()
			result, err := fn(ctx, item)
			if err != nil {
				firstErr = err
				return
			}
			results = append(results, result)
			<-slots
		}(item)
	}
	wg.Wait()
	return results, firstErr
}
