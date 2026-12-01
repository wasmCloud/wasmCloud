package runtime

import (
	"context"
	"fmt"
	"strings"
	"time"

	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	"go.wasmcloud.dev/runtime-operator/v2/pkg/wasmbus"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/emptypb"
)

// HostRoundtripTimeout is the max timeout for host RPC calls.
// Callers can set lower context timeouts as needed.
const HostRoundtripTimeout = 1 * time.Minute

func NewWashHostClient(bus wasmbus.Bus, hostID string) *WashHostClient {
	return &WashHostClient{
		Bus:    bus,
		HostID: hostID,
	}
}

type WashHostClient struct {
	Bus    wasmbus.Bus
	HostID string
}

func (w *WashHostClient) subject(parts ...string) string {
	return strings.Join(append([]string{
		"runtime",
		"host",
		w.HostID,
	}, parts...), ".")
}

func (w *WashHostClient) Heartbeat(ctx context.Context) (*runtimev2.HostHeartbeat, error) {
	var resp runtimev2.HostHeartbeat
	if err := RoundTrip(ctx, w.Bus, w.subject("heartbeat"), &emptypb.Empty{}, &resp); err != nil {
		return nil, err
	}
	return &resp, nil
}

func (w *WashHostClient) Start(ctx context.Context, req *runtimev2.WorkloadStartRequest) (*runtimev2.WorkloadStartResponse, error) {
	var resp runtimev2.WorkloadStartResponse
	if err := RoundTrip(ctx, w.Bus, w.subject("workload.start"), req, &resp); err != nil {
		return nil, err
	}
	return &resp, nil
}

// RenewIdentity replaces only a lease the host authenticates and accepts.
func (w *WashHostClient) RenewIdentity(ctx context.Context, req *runtimev2.WorkloadIdentityRenewRequest) error {
	var resp runtimev2.WorkloadIdentityRenewResponse
	if err := RoundTrip(ctx, w.Bus, w.subject("workload.identity.renew"), req, &resp); err != nil {
		return err
	}
	if resp.Error != "" {
		return fmt.Errorf("host refused identity renewal: %s", resp.Error)
	}
	return nil
}

func (w *WashHostClient) Status(ctx context.Context, req *runtimev2.WorkloadStatusRequest) (*runtimev2.WorkloadStatusResponse, error) {
	var resp runtimev2.WorkloadStatusResponse
	if err := RoundTrip(ctx, w.Bus, w.subject("workload.status"), req, &resp); err != nil {
		return nil, err
	}
	return &resp, nil
}

// Stop requires confirmation for the requested workload. An explicit rejection
// returns both its response and an error; transport failures return no response.
func (w *WashHostClient) Stop(ctx context.Context, req *runtimev2.WorkloadStopRequest) (*runtimev2.WorkloadStopResponse, error) {
	var resp runtimev2.WorkloadStopResponse
	if err := RoundTrip(ctx, w.Bus, w.subject("workload.stop"), req, &resp); err != nil {
		return nil, err
	}
	status := resp.GetWorkloadStatus()
	if status.GetWorkloadId() != req.GetWorkloadId() ||
		(status.GetWorkloadState() != runtimev2.WorkloadState_WORKLOAD_STATE_STOPPING &&
			status.GetWorkloadState() != runtimev2.WorkloadState_WORKLOAD_STATE_NOT_FOUND) {
		// Keep the response so callers can distinguish an explicit rejection
		// from a host that did not answer the RPC.
		return &resp, fmt.Errorf("host %s did not confirm stop for workload %s: %s",
			w.HostID, req.GetWorkloadId(), describeStatus(status))
	}
	return &resp, nil
}

// RoundTrip sends a request and waits for a response.
func RoundTrip[Req proto.Message, Resp proto.Message](ctx context.Context, bus wasmbus.Bus, subject string, req Req, resp Resp) error {
	ctx, cancel := context.WithTimeout(ctx, HostRoundtripTimeout)
	defer cancel()

	json, err := protojson.Marshal(req)
	if err != nil {
		return err
	}

	msg := wasmbus.NewMessage(subject)
	msg.Data = json

	reply, err := bus.Request(ctx, msg)
	if err != nil {
		return err
	}

	return protojson.Unmarshal(reply.Data, resp)
}
