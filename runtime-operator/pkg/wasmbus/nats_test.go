package wasmbus

import (
	"testing"

	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus/wasmbustest"
)

func TestNatsPublishReachesSubscribers(t *testing.T) {
	defer wasmbustest.MustStartNats(t)()

	for _, tc := range []struct {
		name      string
		subject   string
		subscribe func(bus *NatsBus, subject string) (Subscription, error)
		// wantDeliveries is how many of two subscribers get each message.
		wantDeliveries int
	}{
		{
			name:    "subscribe",
			subject: "subsubject",
			subscribe: func(bus *NatsBus, subject string) (Subscription, error) {
				return bus.Subscribe(subject, 1)
			},
			wantDeliveries: 2,
		},
		{
			name:    "queue subscribe",
			subject: "queuesubject",
			subscribe: func(bus *NatsBus, subject string) (Subscription, error) {
				return bus.QueueSubscribe(subject, "group", 1)
			},
			wantDeliveries: 1,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			nc, err := NatsConnect(NatsDefaultURL)
			if err != nil {
				t.Fatal(err)
			}
			defer nc.Close()
			bus := NewNatsBus(nc)

			received := make(chan *Message, 2)
			subs := make([]Subscription, 2)
			for i := range subs {
				sub, err := tc.subscribe(bus, tc.subject)
				if err != nil {
					t.Fatal(err)
				}
				sub.Handle(func(msg *Message) { received <- msg })
				subs[i] = sub
			}

			msg := NewMessage(tc.subject)
			msg.Data = []byte("hello")
			if err := bus.Publish(msg); err != nil {
				t.Fatal(err)
			}
			// Drain returns once the handler has run for every message, so the
			// count below is final.
			for _, sub := range subs {
				if err := sub.Drain(); err != nil {
					t.Fatal(err)
				}
			}
			close(received)

			deliveries := 0
			for got := range received {
				deliveries++
				if got.Subject != tc.subject || string(got.Data) != "hello" {
					t.Errorf("received %q on %q, want %q on %q", got.Data, got.Subject, "hello", tc.subject)
				}
			}
			if deliveries != tc.wantDeliveries {
				t.Fatalf("message was delivered %d times, want %d", deliveries, tc.wantDeliveries)
			}
		})
	}
}

func TestNatsBusReportsClosedConnection(t *testing.T) {
	defer wasmbustest.MustStartNats(t)()
	nc, err := NatsConnect(NatsDefaultURL)
	if err != nil {
		t.Fatal(err)
	}
	nc.Close()
	bus := NewNatsBus(nc)

	for _, tc := range []struct {
		name string
		call func() error
	}{
		{"publish", func() error { return bus.Publish(NewMessage("error")) }},
		{"subscribe", func() error { _, err := bus.Subscribe("error", NoBackLog); return err }},
		{"queue subscribe", func() error { _, err := bus.QueueSubscribe("error", "queue", NoBackLog); return err }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if err := tc.call(); err == nil {
				t.Fatal("expected an error on a closed connection")
			}
		})
	}
}
