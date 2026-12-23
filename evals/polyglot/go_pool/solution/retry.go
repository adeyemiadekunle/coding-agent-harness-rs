package pool

import (
	"context"
	"errors"
	"time"
)

// Policy says how often and how fast Retry tries again.
type Policy struct {
	Attempts int
	Delay    time.Duration
	MaxDelay time.Duration
}

type permanent struct{ err error }

func (p permanent) Error() string { return p.err.Error() }
func (p permanent) Unwrap() error { return p.err }

// Permanent marks an error that trying again cannot fix.
func Permanent(err error) error {
	if err == nil {
		return nil
	}
	return permanent{err}
}

// Retry calls fn until it succeeds or the policy is used up.
func Retry(ctx context.Context, policy Policy, fn func(context.Context) error) error {
	delay := policy.Delay
	var err error
	for i := 1; ; i++ {
		if ctx.Err() != nil {
			return errors.Join(ctx.Err(), err)
		}
		if err = fn(ctx); err == nil {
			return nil
		}
		var stop permanent
		if errors.As(err, &stop) {
			return stop.err
		}
		if i >= policy.Attempts {
			return err
		}
		if policy.MaxDelay > 0 && delay > policy.MaxDelay {
			delay = policy.MaxDelay
		}
		timer := time.NewTimer(delay)
		select {
		case <-ctx.Done():
			timer.Stop()
		case <-timer.C:
		}
		delay *= 2
	}
}
