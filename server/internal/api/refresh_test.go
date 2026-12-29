package api_test

import (
	"context"
	"errors"
	"testing"
	"testing/synctest"
	"time"

	"connectrpc.com/connect"
	"github.com/google/uuid"

	apiv1 "github.com/laminara/laminara/gen/go/laminara/api/v1"
	"github.com/laminara/laminara/server/internal/api"
	"github.com/laminara/laminara/server/internal/auth"
)

func TestBackgroundRefreshAfterAccessExpiry(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		ctx := context.Background()
		cfg := auth.DefaultConfig()
		accounts := auth.NewService(secondFactorProvider{}, auth.NewMemorySessionStore(), cfg)
		service := api.NewService(api.Options{Auth: accounts})
		first, err := accounts.Login(ctx, "neo", "matrix", "654321")
		if err != nil {
			t.Fatal(err)
		}
		time.Sleep(cfg.AccessTTL + time.Second)
		if _, err := accounts.ValidateAccess(ctx, first.Access); !errors.Is(err, auth.ErrInvalidToken) {
			t.Fatalf("expected expired access token, got %v", err)
		}
		request := connect.NewRequest(&apiv1.RefreshRequest{Refresh: first.Refresh})
		response, err := service.Refresh(ctx, request)
		if err != nil {
			t.Fatal(err)
		}
		next := response.Msg.Tokens
		if _, err := accounts.ValidateAccess(ctx, next.Access); err != nil {
			t.Fatal(err)
		}
		if next.AccessExpiresUnixNanos != time.Now().Add(cfg.AccessTTL).UnixNano() {
			t.Fatal("access token lifetime was not renewed")
		}
		if next.RefreshExpiresUnixNanos != first.RefreshExpires.UnixNano() {
			t.Fatal("background refresh counted as user activity")
		}
	})
}

type interruptedRefreshStore struct {
	auth.SessionStore
	readErr, writeErr error
}

func (s *interruptedRefreshStore) Get(ctx context.Context, id uuid.UUID) (*auth.Session, error) {
	if s.readErr != nil {
		return nil, s.readErr
	}
	return s.SessionStore.Get(ctx, id)
}

func (s *interruptedRefreshStore) Update(ctx context.Context, session *auth.Session) error {
	if s.writeErr != nil {
		return s.writeErr
	}
	return s.SessionStore.Update(ctx, session)
}

func TestRefreshDistinguishesStoreOutageFromEndedSession(t *testing.T) {
	ctx := context.Background()
	outage := errors.New("temporary session store failure")
	for _, step := range []string{"read", "write"} {
		t.Run(step, func(t *testing.T) {
			store := &interruptedRefreshStore{SessionStore: auth.NewMemorySessionStore()}
			accounts := auth.NewService(secondFactorProvider{}, store, auth.DefaultConfig())
			service := api.NewService(api.Options{Auth: accounts})
			first, err := accounts.Login(ctx, "neo", "matrix", "654321")
			if err != nil {
				t.Fatal(err)
			}
			if step == "read" {
				store.readErr = outage
			} else {
				store.writeErr = outage
			}
			request := connect.NewRequest(&apiv1.RefreshRequest{Refresh: first.Refresh})
			if _, err := service.Refresh(ctx, request); connect.CodeOf(err) != connect.CodeUnavailable {
				t.Fatalf("store outage returned %v, want unavailable", connect.CodeOf(err))
			}
			store.readErr, store.writeErr = nil, nil
			retry, err := service.Refresh(ctx, request)
			if err != nil {
				t.Fatal(err)
			}
			if _, err := accounts.ValidateAccess(ctx, retry.Msg.Tokens.Access); err != nil {
				t.Fatal(err)
			}
			if err := accounts.Logout(ctx, retry.Msg.Tokens.Access); err != nil {
				t.Fatal(err)
			}
			revoked := connect.NewRequest(&apiv1.RefreshRequest{Refresh: retry.Msg.Tokens.Refresh})
			if _, err := service.Refresh(ctx, revoked); connect.CodeOf(err) != connect.CodeUnauthenticated {
				t.Fatalf("revoked session returned %v, want unauthenticated", connect.CodeOf(err))
			}
		})
	}
}
