package pool

import (
	"context"
	"errors"
	"fmt"
	"runtime"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

var errBoom = errors.New("boom")

func within(t *testing.T, limit time.Duration, run func()) {
	t.Helper()
	done := make(chan struct{})
	go func() { defer close(done); run() }()
	select {
	case <-done:
	case <-time.After(limit):
		t.Fatal("took too long")
	}
}

func TestLimit(t *testing.T) {
	for _, limit := range []int{-1, 0, 1, 3} {
		want := int32(limit)
		if want < 1 {
			want = 1
		}
		var running, most int32
		within(t, 5*time.Second, func() {
			_, err := Map(context.Background(), limit, make([]int, 12), func(context.Context, int) (int, error) {
				now := atomic.AddInt32(&running, 1)
				for old := atomic.LoadInt32(&most); now > old && !atomic.CompareAndSwapInt32(&most, old, now); {
					old = atomic.LoadInt32(&most)
				}
				time.Sleep(5 * time.Millisecond)
				atomic.AddInt32(&running, -1)
				return 0, nil
			})
			if err != nil {
				t.Error(err)
			}
		})
		if most != want {
			t.Errorf("limit %d ran %d at once", limit, most)
		}
	}
}

func TestFailureCancelsAndWaits(t *testing.T) {
	var started, ended int32
	within(t, 5*time.Second, func() {
		got, err := Map(context.Background(), 2, make([]int, 50), func(ctx context.Context, _ int) (int, error) {
			n := atomic.AddInt32(&started, 1)
			defer atomic.AddInt32(&ended, 1)
			if n == 2 {
				return 0, errBoom
			}
			<-ctx.Done()
			time.Sleep(20 * time.Millisecond)
			return 0, ctx.Err()
		})
		if got != nil || !errors.Is(err, errBoom) {
			t.Errorf("got %v, %v", got, err)
		}
		if errors.Is(err, context.Canceled) {
			t.Error("reported the cancelled call instead of the failure")
		}
	})
	if started != 2 || ended != 2 {
		t.Errorf("started %d, ended %d", started, ended)
	}
}

func TestErrorNamesTheItem(t *testing.T) {
	_, err := Map(context.Background(), 1, make([]int, 20), func() func(context.Context, int) (int, error) {
		i := 0
		return func(context.Context, int) (int, error) {
			i++
			if i == 14 {
				return 0, errBoom
			}
			return 0, nil
		}
	}())
	if err == nil || !strings.Contains(err.Error(), "13") || !errors.Is(err, errBoom) {
		t.Errorf("got %v", err)
	}
}

func TestCallerCancels(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	var started int32
	within(t, 5*time.Second, func() {
		got, err := Map(ctx, 1, make([]int, 50), func(context.Context, int) (int, error) {
			if atomic.AddInt32(&started, 1) == 3 {
				cancel()
			}
			return 0, nil
		})
		if got != nil || !errors.Is(err, context.Canceled) {
			t.Errorf("got %v, %v", got, err)
		}
	})
	if started != 3 {
		t.Errorf("started %d", started)
	}
	started = 0
	got, err := Map(ctx, 4, []int{1}, func(context.Context, int) (int, error) {
		started++
		return 0, nil
	})
	if got != nil || started != 0 || !errors.Is(err, context.Canceled) {
		t.Errorf("got %v, %v after %d calls", got, err, started)
	}
}

func TestDoneBeforeCancel(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	got, err := Map(ctx, 1, []int{1, 2}, func(_ context.Context, n int) (int, error) {
		if n == 2 {
			cancel()
		}
		return n, nil
	})
	if err != nil || len(got) != 2 {
		t.Errorf("got %v, %v", got, err)
	}
}

func TestPanic(t *testing.T) {
	_, err := Map(context.Background(), 2, []int{1, 2}, func(_ context.Context, n int) (int, error) {
		if n == 2 {
			panic("kaboom")
		}
		return n, nil
	})
	if err == nil || !strings.Contains(err.Error(), "kaboom") {
		t.Errorf("got %v", err)
	}
}

func TestEmptyAndLeaks(t *testing.T) {
	before := runtime.NumGoroutine()
	got, err := Map(context.Background(), 2, nil, func(context.Context, int) (int, error) { return 0, nil })
	if got == nil || len(got) != 0 || err != nil {
		t.Errorf("got %v, %v", got, err)
	}
	for i := 0; i < 20; i++ {
		_, _ = Map(context.Background(), 4, make([]int, 20), func(context.Context, int) (int, error) { return 0, errBoom })
	}
	time.Sleep(50 * time.Millisecond)
	if after := runtime.NumGoroutine(); after > before+2 {
		t.Errorf("%d goroutines before, %d after", before, after)
	}
}

func TestRetryWaits(t *testing.T) {
	var calls []time.Time
	err := Retry(context.Background(), Policy{Attempts: 5, Delay: 20 * time.Millisecond, MaxDelay: 50 * time.Millisecond}, func(context.Context) error {
		calls = append(calls, time.Now())
		return fmt.Errorf("try %d", len(calls))
	})
	end := time.Now()
	if len(calls) != 5 || err == nil || err.Error() != "try 5" {
		t.Fatalf("got %v after %d calls", err, len(calls))
	}
	for i, least := range []time.Duration{20, 40, 50, 50} {
		wait := calls[i+1].Sub(calls[i])
		if wait < least*time.Millisecond || wait > least*time.Millisecond+150*time.Millisecond {
			t.Errorf("wait %d was %v", i, wait)
		}
	}
	if end.Sub(calls[4]) > 45*time.Millisecond {
		t.Error("waited after the last attempt")
	}
}

func TestRetryPermanent(t *testing.T) {
	calls := 0
	err := Retry(context.Background(), Policy{Attempts: 5}, func(context.Context) error {
		calls++
		return Permanent(errBoom)
	})
	if err != errBoom || calls != 1 {
		t.Errorf("got %v after %d calls", err, calls)
	}
	if Permanent(nil) != nil {
		t.Error("Permanent(nil) is not nil")
	}
	calls = 0
	_ = Retry(context.Background(), Policy{}, func(context.Context) error { calls++; return errBoom })
	if calls != 1 {
		t.Errorf("no attempts set: %d calls", calls)
	}
}

func TestRetryContext(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Millisecond)
	defer cancel()
	within(t, time.Second, func() {
		err := Retry(ctx, Policy{Attempts: 3, Delay: time.Hour}, func(context.Context) error { return errBoom })
		if !errors.Is(err, context.DeadlineExceeded) || !errors.Is(err, errBoom) {
			t.Errorf("got %v", err)
		}
	})
	calls := 0
	err := Retry(ctx, Policy{Attempts: 3}, func(context.Context) error { calls++; return nil })
	if calls != 0 || !errors.Is(err, context.DeadlineExceeded) {
		t.Errorf("got %v after %d calls", err, calls)
	}
}
