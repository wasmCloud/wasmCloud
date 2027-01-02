package runtime

import (
	"context"
	"errors"
	"testing"

	"golang.org/x/sync/semaphore"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/client-go/util/retry"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/config"
)

type deleteTestClient struct {
	client.Client
	delete func(context.Context, client.Object, ...client.DeleteOption) error
}

func (c *deleteTestClient) Delete(ctx context.Context, obj client.Object, opts ...client.DeleteOption) error {
	return c.delete(ctx, obj, opts...)
}

// The list a cleanup works from can be out of date, so each delete names the
// exact object it saw.
func TestRecoveryHostFinalizeDeletesOnlyTheListedObject(t *testing.T) {
	workload := workloadForHost("assigned", testHeartbeatHostID)
	workload.UID = "listed-object"
	base := newHostFinalizeClient(t, workload)
	listed := &runtimev1alpha1.Workload{}
	if err := base.Get(t.Context(), client.ObjectKeyFromObject(workload), listed); err != nil {
		t.Fatal(err)
	}
	deletes := 0
	r := &HostReconciler{apiReader: base, deleteSlots: semaphore.NewWeighted(hostFinalizeDeleteConcurrency), Client: &deleteTestClient{Client: base, delete: func(_ context.Context, _ client.Object, opts ...client.DeleteOption) error {
		deletes++
		preconditions := (&client.DeleteOptions{}).ApplyOptions(opts).Preconditions
		if preconditions == nil || preconditions.UID == nil || preconditions.ResourceVersion == nil {
			return errors.New("delete lacked identity and version preconditions")
		}
		if *preconditions.UID != listed.UID || *preconditions.ResourceVersion != listed.ResourceVersion {
			t.Errorf("delete preconditions = %s at %s, want %s at %s",
				*preconditions.UID, *preconditions.ResourceVersion, listed.UID, listed.ResourceVersion)
		}
		return nil
	}}}
	if err := r.finalize(t.Context(), &runtimev1alpha1.Host{HostID: testHeartbeatHostID}); err != nil {
		t.Fatal(err)
	}
	if deletes != 1 {
		t.Fatalf("delete called %d times, want 1", deletes)
	}
}

// A conflict means the listed Workload is out of date, not that it may be
// deleted: whatever now lives under its name is deleted only if it is the same
// object, still assigned to the retiring host. If it keeps changing, the retries
// run out and the conflict is returned, which keeps the Host finalizer.
func TestRecoveryHostFinalizeRechecksConflictedWorkloads(t *testing.T) {
	const originalUID = "same-object"
	original := workloadForHost("assigned", testHeartbeatHostID)
	original.UID, original.ResourceVersion = originalUID, "100"
	live := func(hostID string, uid types.UID) *runtimev1alpha1.Workload {
		fresh := original.DeepCopy()
		fresh.Status.HostID, fresh.UID, fresh.ResourceVersion = hostID, uid, "101"
		return fresh
	}

	for _, tt := range []struct {
		name string
		// live is what the API server holds when the conflict is refreshed.
		live *runtimev1alpha1.Workload
		// conflicts is how many deletes the API server refuses.
		conflicts   int
		wantDeletes int
		wantErr     bool
	}{
		{name: "same assignment", live: live(testHeartbeatHostID, originalUID), conflicts: 1, wantDeletes: 2},
		{name: "reassigned", live: live("replacement-host", originalUID), conflicts: 1, wantDeletes: 1},
		{name: "recreated under the same name", live: live(testHeartbeatHostID, "replacement-object"), conflicts: 1, wantDeletes: 1},
		{name: "already gone", conflicts: 1, wantDeletes: 1},
		{
			// Each retry rereads, finds the same object, and conflicts again.
			name: "keeps conflicting until retries run out", live: live(testHeartbeatHostID, originalUID),
			conflicts: retry.DefaultRetry.Steps, wantDeletes: retry.DefaultRetry.Steps, wantErr: true,
		},
	} {
		t.Run(tt.name, func(t *testing.T) {
			var objs []client.Object
			if tt.live != nil {
				objs = append(objs, tt.live)
			}
			base := newHostFinalizeClient(t, objs...)
			deletes := 0
			r := &HostReconciler{apiReader: base, Client: &deleteTestClient{Client: base, delete: func(_ context.Context, obj client.Object, opts ...client.DeleteOption) error {
				deletes++
				if deletes > 1 {
					if version := (&client.DeleteOptions{}).ApplyOptions(opts).Preconditions.ResourceVersion; *version != tt.live.ResourceVersion {
						t.Errorf("delete used resourceVersion %s, want %s", *version, tt.live.ResourceVersion)
					}
				}
				if deletes > tt.conflicts {
					return nil
				}
				return apierrors.NewConflict(runtimev1alpha1.GroupVersion.WithResource("workloads").GroupResource(), obj.GetName(), errors.New("version changed"))
			}}}
			err := r.deleteAssignedWorkload(context.Background(), original, testHeartbeatHostID)
			if tt.wantErr != apierrors.IsConflict(err) || (!tt.wantErr && err != nil) {
				t.Fatalf("deleteAssignedWorkload returned %v, want conflict: %t", err, tt.wantErr)
			}
			if deletes != tt.wantDeletes {
				t.Fatalf("delete called %d times, want %d", deletes, tt.wantDeletes)
			}
		})
	}
}

func TestHostControllerKeepsAWorkerForReplacements(t *testing.T) {
	host := runtimev1alpha1.GroupVersion.WithKind("Host").GroupKind().String()
	for _, tt := range []struct {
		name    string
		manager config.Controller
		want    int
	}{
		{name: "untuned", want: minHostWorkers},
		{name: "manager-wide single worker", manager: config.Controller{MaxConcurrentReconciles: 1}, want: minHostWorkers},
		{name: "manager-wide more workers", manager: config.Controller{MaxConcurrentReconciles: 6}, want: 6},
		{name: "host single worker", manager: config.Controller{GroupKindConcurrency: map[string]int{host: 1}}, want: minHostWorkers},
		{
			name:    "host entry wins over manager-wide",
			manager: config.Controller{MaxConcurrentReconciles: 1, GroupKindConcurrency: map[string]int{host: 4}},
			want:    4,
		},
		{
			name:    "other kinds are ignored",
			manager: config.Controller{GroupKindConcurrency: map[string]int{"Workload.runtime.wasmcloud.dev": 9}},
			want:    minHostWorkers,
		},
	} {
		t.Run(tt.name, func(t *testing.T) {
			if got := hostControllerOptions(tt.manager).MaxConcurrentReconciles; got != tt.want {
				t.Fatalf("got %d workers, want %d", got, tt.want)
			}
		})
	}
}
