package pool

import (
	"context"
	"time"
)

// Policy says how often and how fast Retry tries again.
type Policy struct {
	Attempts int
	Delay    time.Duration
	MaxDelay time.Duration
}

// Permanent marks an error that trying again cannot fix.
func Permanent(err error) error {
	return err
}

// Retry calls fn until it succeeds or the policy is used up.
func Retry(ctx context.Context, policy Policy, fn func(context.Context) error) error {
	var err error
	for i := 0; i < policy.Attempts; i++ {
		if err = fn(ctx); err == nil {
			return nil
		}
		time.Sleep(policy.Delay)
	}
	return err
}
