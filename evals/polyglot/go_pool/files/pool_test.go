package pool

import (
	"context"
	"errors"
	"reflect"
	"testing"
	"time"
)

func TestMapKeepsOrder(t *testing.T) {
	got, err := Map(context.Background(), 3, []int{3, 1, 2}, func(_ context.Context, n int) (int, error) {
		time.Sleep(time.Duration(n) * 5 * time.Millisecond)
		return n * 10, nil
	})
	if err != nil || !reflect.DeepEqual(got, []int{30, 10, 20}) {
		t.Fatalf("got %v, %v", got, err)
	}
}

func TestMapReturnsTheError(t *testing.T) {
	boom := errors.New("boom")
	_, err := Map(context.Background(), 2, []int{1, 2, 3, 4}, func(_ context.Context, n int) (int, error) {
		if n == 2 {
			return 0, boom
		}
		return n, nil
	})
	if !errors.Is(err, boom) {
		t.Fatalf("got %v", err)
	}
}

func TestRetrySucceedsLater(t *testing.T) {
	calls := 0
	err := Retry(context.Background(), Policy{Attempts: 3}, func(context.Context) error {
		calls++
		if calls < 3 {
			return errors.New("not yet")
		}
		return nil
	})
	if err != nil || calls != 3 {
		t.Fatalf("got %v after %d calls", err, calls)
	}
}
