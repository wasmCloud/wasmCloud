package condition

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"time"

	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"k8s.io/apimachinery/pkg/types"
	"k8s.io/apimachinery/pkg/util/wait"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/controller/controllerutil"
	"sigs.k8s.io/controller-runtime/pkg/log"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"
)

var errStatusUnknown = errors.New("status unknown")
var errNoop = errors.New("no-op")
var errStatusSkip = errors.New("skipping reconciliation")

const repeatedErrorLogInterval = 10 * time.Minute

// ErrSkipReconciliation is an error that indicates the reconciliation should be skipped.
// Used to indicate that the object is not ready for reconciliation or not owned by the controller.
// Only checked in PreHooks.
func ErrSkipReconciliation() error {
	return errStatusSkip
}

// ErrStatusUnknown wraps an error with a status unknown error.
// Used to indicate the status of a given condition is unknown during reconciliation.
func ErrStatusUnknown(e error) error {
	return fmt.Errorf("%w: %v", errStatusUnknown, e)
}

// IsStatusUnknown reports whether err was produced by ErrStatusUnknown.
// Exposes the unexported sentinel for callers that need to
// distinguish "we're waiting on something" from a hard error.
func IsStatusUnknown(err error) bool {
	return errors.Is(err, errStatusUnknown)
}

// reasonedError fails a condition with its own reason.
// +kubebuilder:object:generate=false
type reasonedError struct {
	reason ConditionReason
	err    error
}

func (e *reasonedError) Error() string { return e.err.Error() }

func (e *reasonedError) Unwrap() error { return e.err }

// ErrWithReason fails a condition with reason rather than "Reconcile", so a
// failure that needs its own remedy can be told from the rest.
func ErrWithReason(reason ConditionReason, err error) error {
	return &reasonedError{reason: reason, err: err}
}

// ErrorConditionFor is the condition condType takes for err: its
// ErrWithReason reason, else "Reconcile".
func ErrorConditionFor(condType ConditionType, err error) Condition {
	var reasoned *reasonedError
	if errors.As(err, &reasoned) {
		return ErrorCondition(condType, reasoned.reason, err)
	}
	return ErrorCondition(condType, "Reconcile", err)
}

// ErrNoop is an error that indicates no changes should be made to the status.
// Used to indicate the reconciler is not ready to change the condition status yet.
func ErrNoop() error {
	return errNoop
}

// ConditionedType is an interface for objects that have a ConditionedStatus.
// See `condition.ConditionedStatus` for more information.
// +kubebuilder:object:generate=false
type ConditionedType interface {
	client.Object
	ConditionedStatus() *ConditionedStatus
	InitializeConditionedStatus()
}

// AnyConditionedReconciler is an interface for reconcilers that reconcile objects with conditions.
// The ConditionedReconciler is a typed version of this interface.
// +kubebuilder:object:generate=false
type AnyConditionedReconciler interface {
	Reconcile(context.Context, reconcile.Request) (reconcile.Result, error)
}

// FinalizerFunc is a function that finalizes an object.
// +kubebuilder:object:generate=false
type FinalizerFunc[T ConditionedType] func(context.Context, T) error

// HandleFinalizer ensures that the finalizer is present on the object.
// If the finalizer is not present, it adds it and updates the object.
// If the finalizer is present, it calls the finalizeFunc and removes the finalizer.
// It returns true if the object was updated. Reconcilers can use this to requeue.
func HandleFinalizer[T ConditionedType](
	ctx context.Context,
	c client.Client,
	obj T,
	finalizer string,
	finalizeFunc FinalizerFunc[T]) (bool, error) {
	if obj.GetDeletionTimestamp().IsZero() && !controllerutil.ContainsFinalizer(obj, finalizer) {
		// Patching in the finalizer verus a read-modify-write Update, in case the object was
		// updated by another process, and the cache is stale.
		patch := client.MergeFrom(obj.DeepCopyObject().(client.Object))
		controllerutil.AddFinalizer(obj, finalizer)
		if err := c.Patch(ctx, obj, patch); err != nil {
			return false, err
		}
		return true, nil
	}

	if !obj.GetDeletionTimestamp().IsZero() && controllerutil.ContainsFinalizer(obj, finalizer) {
		if err := finalizeFunc(ctx, obj); err != nil {
			return false, err
		}
		patch := client.MergeFrom(obj.DeepCopyObject().(client.Object))
		controllerutil.RemoveFinalizer(obj, finalizer)
		if err := c.Patch(ctx, obj, patch); err != nil {
			return false, err
		}
		return true, nil
	}

	return false, nil
}

// NewConditionedReconciler creates a new Typed ConditionedReconciler.
// Objects will be reconciled at the given interval.
func NewConditionedReconciler[T ConditionedType](
	c client.Client,
	scheme *runtime.Scheme,
	obj T,
	interval time.Duration,
) *ConditionedReconciler[T] {
	return &ConditionedReconciler[T]{
		obj:           obj,
		client:        c,
		scheme:        scheme,
		interval:      interval,
		finalizerFunc: func(context.Context, T) error { return nil },
	}
}

type conditionFunc[T ConditionedType] func(context.Context, T) error

type conditionPair[T ConditionedType] struct {
	condition ConditionType
	fn        conditionFunc[T]
}

// ConditionedReconciler is a reconciler that reconciles objects with many conditions.
// It encodes the core kubernetes pattern of reconciling objects with conditions & finalizer.
// Each condition is a function that updates the object's status.
// Functions are executed in first-in/first-out order, and all functions are called for each reconciliation.
// The status is updated after all functions have been called.
// A finalizer name is required to use the finalizer, and the finalizer function is called before the object is deleted.
// A useful pattern is to have a "Ready" condition as the last condition, validating the status of all previous ones.
// +kubebuilder:object:generate=false
type ConditionedReconciler[T ConditionedType] struct {
	obj           T
	client        client.Client
	scheme        *runtime.Scheme
	interval      time.Duration
	beforeHooks   []conditionFunc[T]
	afterHooks    []conditionFunc[T]
	conditions    []conditionPair[T]
	finalizerFunc func(context.Context, T) error
	finalizerName string
	// separateFinalizer leaves deletion to a controller with its own workers.
	separateFinalizer bool
	// trackGeneration stamps each condition with the generation it was
	// computed for. See TrackGeneration.
	trackGeneration        bool
	batchStatusUpdates     bool
	readyRequeueInterval   func(T) time.Duration
	optimisticStatusWrites bool
	// conflictReader and conflictRebase let a status patch rejected by the
	// optimistic lock be reapplied to the same object. See RetryStatusConflicts.
	conflictReader client.Reader
	conflictRebase func(fresh, desired T) bool
}

// restampOnly reports whether next differs from current in its generation
// alone.
func restampOnly(current, next Condition) bool {
	if current.ObservedGeneration == next.ObservedGeneration {
		return false
	}
	next.ObservedGeneration = current.ObservedGeneration
	return current.Equal(next)
}

// TrackGeneration stamps every condition this reconciler sets with the
// object's generation. A pass stops at the first condition that changes, so
// the ones after it can describe an older spec; the stamp lets a reader tell.
//
// A condition whose function returns ErrNoop is not set, so it keeps its old
// stamp for as long as it does, and a reader waiting for the current one waits
// that long. Conditions of a reconciler that tracks generations should not
// return ErrNoop.
func (r *ConditionedReconciler[T]) TrackGeneration() {
	r.trackGeneration = true
}

// BatchStatusUpdates lets later conditions read earlier changes in the same
// pass. Use it only when condition functions do not require those earlier
// changes to have been persisted first. Hard errors and explicit skips
// still stop a pass at the existing boundary.
func (r *ConditionedReconciler[T]) BatchStatusUpdates() {
	r.batchStatusUpdates = true
}

// ReadyRequeueInterval overrides periodic reconciliation for healthy objects.
// Events and condition transitions still queue the object immediately.
// A nonpositive interval retains the existing periodic schedule.
func (r *ConditionedReconciler[T]) ReadyRequeueInterval(interval time.Duration) {
	r.ReadyRequeueIntervalFor(func(T) time.Duration { return interval })
}

// ReadyRequeueIntervalFor selects the healthy polling interval per object.
// A nonpositive result uses the ordinary periodic schedule.
func (r *ConditionedReconciler[T]) ReadyRequeueIntervalFor(interval func(T) time.Duration) {
	r.readyRequeueInterval = interval
}

// OptimisticStatusWrites prevents a stale cached object from publishing
// status after another write advanced its resource version.
func (r *ConditionedReconciler[T]) OptimisticStatusWrites() {
	r.optimisticStatusWrites = true
}

// statusConflictAttempts bounds how often a conflicted status patch is
// reapplied in one pass before the pass is requeued.
const statusConflictAttempts = 3

// errStaleVerdict is the conflict reported when a rebase refuses a fresh read:
// another writer changed what the pass's conclusions were drawn from.
var errStaleVerdict = apierrors.NewConflict(schema.GroupResource{}, "",
	errors.New("a concurrent write invalidated this pass's conclusions"))

// RetryStatusConflicts turns on OptimisticStatusWrites and, when the lock
// rejects a status patch, rereads the object through reader (uncached) instead
// of discarding the pass. If the object is the same one (same UID), rebase
// reconciles the pass's desired status with the fresh read, for fields another
// writer may own, and the pass's changes are patched again under the fresh
// resource version. A replaced or deleted object is never written.
//
// rebase returns false when the fresh read invalidates what the pass concluded
// (a verdict computed from a field the other writer just changed). The pass is
// then dropped and requeued, as with plain OptimisticStatusWrites, and its
// post-hooks do not run.
//
// Use it when another writer updates the same object often, so a conflict is
// expected rather than a sign that the pass's conclusions are stale. rebase
// may be nil when the pass owns every field it writes.
func (r *ConditionedReconciler[T]) RetryStatusConflicts(reader client.Reader, rebase func(fresh, desired T) bool) {
	r.optimisticStatusWrites = true
	r.conflictReader = reader
	r.conflictRebase = rebase
}

// AddPreHook adds a function to be called before the conditions are evaluated.
// Functions are executed in first-in/first-out order.
// A failure in a pre-hook will prevent the conditions from being evaluated.
// To completely skip reconciliation, return `ErrSkipReconciliation`.
func (r *ConditionedReconciler[T]) AddPreHook(fn func(context.Context, T) error) {
	r.beforeHooks = append(r.beforeHooks, fn)
}

// AddPostHook adds a function to be called after the conditions are evaluated.
// Functions are executed in first-in/first-out order.
// Post-hooks are AFTER conditions, and AFTER the object status has been updated.
// To skip the remaining post-hooks, return `ErrSkipReconciliation`.
func (r *ConditionedReconciler[T]) AddPostHook(fn func(context.Context, T) error) {
	r.afterHooks = append(r.afterHooks, fn)
}

// SetCondition sets a reconcile function for the given condition type.
func (r *ConditionedReconciler[T]) SetCondition(ct ConditionType, fn func(context.Context, T) error) {
	r.conditions = append(r.conditions, conditionPair[T]{condition: ct, fn: fn})
}

// SetFinalizer sets the finalizer name and function for the reconciler.
// Only one finalizer per controller.
func (r *ConditionedReconciler[T]) SetFinalizer(finalizer string, fn func(context.Context, T) error) {
	r.finalizerName = finalizer
	r.finalizerFunc = fn
}

// SeparateFinalizer keeps cleanup from occupying the workers that reconcile live
// objects. Reconcile still installs the finalizer, but leaves deleting objects to
// the returned reconciler. Register it with a separate controller that watches
// both deletion transitions and objects already deleting at startup. Like the
// other configuration methods, call this before starting either controller.
func (r *ConditionedReconciler[T]) SeparateFinalizer() reconcile.Reconciler {
	r.separateFinalizer = true
	return reconcile.Func(r.reconcileFinalizer)
}

func (r *ConditionedReconciler[T]) reconcileFinalizer(ctx context.Context, req reconcile.Request) (reconcile.Result, error) {
	obj := r.obj.DeepCopyObject().(T)
	if err := r.client.Get(ctx, req.NamespacedName, obj); err != nil {
		return reconcile.Result{}, client.IgnoreNotFound(err)
	}
	if obj.GetDeletionTimestamp().IsZero() || r.finalizerName == "" {
		return reconcile.Result{}, nil
	}
	_, err := HandleFinalizer(ctx, r.client, obj, r.finalizerName, r.finalizerFunc)
	return reconcile.Result{}, err
}

type ctxKey string

type ReconcilerContext struct {
	ForceUpdate       bool
	ForceRequeue      bool
	OptimisticLock    bool
	ReconcileInterval time.Duration
	// generation stamps the condition being reconciled. See StampGeneration.
	generation int64
}

const ctxKeyReconcilerContext = ctxKey("reconciler-context")

// GetReconcilerContext retrieves the ReconcilerContext from the context.
func GetReconcilerContext(ctx context.Context) *ReconcilerContext {
	if v, ok := ctx.Value(ctxKeyReconcilerContext).(*ReconcilerContext); ok {
		return v
	}
	// return a dummy
	return &ReconcilerContext{}
}

// ForceStatusUpdate forces a full "Status" update, regardless if conditions have changed.
func ForceStatusUpdate(ctx context.Context) {
	GetReconcilerContext(ctx).ForceUpdate = true
}

// RequireOptimisticLock makes this pass's status patch conditional on the object
// not having changed since it was read, for a condition that records a decision
// a stale read would make differently. A conflict requeues the object instead.
func RequireOptimisticLock(ctx context.Context) {
	GetReconcilerContext(ctx).OptimisticLock = true
}

// ForceRequeue forces an immediate requeue, regardless if status has changed.
func ForceRequeue(ctx context.Context) {
	GetReconcilerContext(ctx).ForceRequeue = true
}

// StampGeneration stamps the condition being reconciled with the generation it
// holds for, in place of TrackGeneration's stamp. ErrNoop keeps the old stamp.
func StampGeneration(ctx context.Context, generation int64) {
	GetReconcilerContext(ctx).generation = generation
}

// Reconcile reconciles the object with the given request.
// implements the `AnyConditionedReconciler` and `reconcile.Reconciler` interfaces.
func (r *ConditionedReconciler[T]) Reconcile(ctx context.Context, req reconcile.Request) (reconcile.Result, error) {
	obj := r.obj.DeepCopyObject().(T)
	if err := r.client.Get(ctx, req.NamespacedName, obj); err != nil {
		return reconcile.Result{}, client.IgnoreNotFound(err)
	}
	if r.separateFinalizer && !obj.GetDeletionTimestamp().IsZero() {
		return reconcile.Result{}, nil
	}

	// NOTE(lxf): this means we only auto-initialize conditions if finalizer name is set.
	if r.finalizerName != "" {
		finalizerChanged, finalizerErr := HandleFinalizer(
			ctx,
			r.client,
			obj,
			r.finalizerName, r.finalizerFunc)
		if finalizerErr != nil {
			return reconcile.Result{}, finalizerErr
		}

		// A removed finalizer leaves nothing to reconcile. An added one needs no
		// requeue: the Patch refreshed obj, and a finalizer change doesn't bump
		// the generation that GenerationChangedPredicate watches.
		if finalizerChanged && !obj.GetDeletionTimestamp().IsZero() {
			return reconcile.Result{}, nil
		}
	}

	return r.reconcileConditions(ctx, obj)
}

func (r *ConditionedReconciler[T]) reconcileConditions(ctx context.Context, obj T) (reconcile.Result, error) {
	originalObject := obj.DeepCopyObject().(T)

	reconcilerCtx := &ReconcilerContext{
		ReconcileInterval: r.interval,
		OptimisticLock:    r.optimisticStatusWrites,
	}
	condCtx := context.WithValue(ctx, ctxKeyReconcilerContext, reconcilerCtx)

	for _, hook := range r.beforeHooks {
		if err := hook(condCtx, obj); err != nil {
			if errors.Is(err, errStatusSkip) {
				// If the pre-hook returns ErrSkipReconciliation, we skip the reconciliation.
				// This is useful for cases where we need to wait for a resource to be ready.
				return reconcile.Result{RequeueAfter: reconcilerCtx.ReconcileInterval}, nil
			}

			return reconcile.Result{}, err
		}
	}

	conditions := obj.ConditionedStatus()
	var failures []conditionFailure
	for _, condEntry := range r.conditions {
		currentCondition := conditions.GetCondition(condEntry.condition)
		reconcilerCtx.generation = 0

		stamp := func(c Condition) Condition {
			switch {
			case reconcilerCtx.generation != 0:
				c.ObservedGeneration = reconcilerCtx.generation
			case r.trackGeneration:
				c.ObservedGeneration = obj.GetGeneration()
			}
			// A restamp, or a dropped stamp, is not a transition.
			if restampOnly(currentCondition, c) {
				c.LastTransitionTime = currentCondition.LastTransitionTime
			}
			return c
		}

		batch := r.batchStatusUpdates
		condErr := condEntry.fn(condCtx, obj)
		if condErr != nil {
			if errors.Is(condErr, errStatusUnknown) {
				conditions.SetConditions(stamp(UnknownCondition(condEntry.condition, "Reconcile", condErr.Error())))
			} else if errors.Is(condErr, errNoop) {
				// NOTE(lxf): if the condition function returns ErrNoop, we skip the condition.
				// This is useful for cases where we need to wait for a resource to be ready.
				continue
			} else if errors.Is(condErr, errStatusSkip) {
				// If the condition function returns ErrSkipReconciliation, we cut the reconciliation short.
				conditions.SetConditions(stamp(ReadyCondition(condEntry.condition)))
				break
			} else {
				conditions.SetConditions(stamp(ErrorConditionFor(condEntry.condition, condErr)))
				batch = false
				failures = append(failures, conditionFailure{currentCondition, conditions.GetCondition(condEntry.condition)})
			}
		} else {
			conditions.SetConditions(stamp(ReadyCondition(condEntry.condition)))
		}

		// A condition that only took the new generation still needs writing,
		// but it has not changed state, so the pass goes on and every condition
		// takes the new generation in one reconcile rather than one each.
		if next := conditions.GetCondition(condEntry.condition); restampOnly(currentCondition, next) {
			reconcilerCtx.ForceUpdate = true
			continue
		}

		// NOTE(lxf): we only update the status if the condition has changed.
		if !currentCondition.Equal(conditions.GetCondition(condEntry.condition)) {
			reconcilerCtx.ForceRequeue = true
			reconcilerCtx.ForceUpdate = true
			if !batch {
				break
			}
		}
	}

	if reconcilerCtx.ForceUpdate {
		if err := r.patchStatus(ctx, originalObject, obj, reconcilerCtx.OptimisticLock); err != nil {
			if apierrors.IsConflict(err) {
				log.FromContext(ctx).V(1).Info("status patch built from a stale read was rejected; requeueing")
				return reconcile.Result{RequeueAfter: time.Second}, nil
			}
			// A deleting object can finish going during this pass. On any other
			// object NotFound is a real failure, such as a CRD with no status
			// subresource.
			if apierrors.IsNotFound(err) && !obj.GetDeletionTimestamp().IsZero() {
				return reconcile.Result{}, nil
			}
			return reconcile.Result{}, err
		}
	}
	logNewFailures(ctx, failures)

	for _, hook := range r.afterHooks {
		if err := hook(condCtx, obj); err != nil {
			if errors.Is(err, errStatusSkip) {
				// If the post-hook returns ErrSkipReconciliation, we skip the remaining hooks.
				break
			}

			return reconcile.Result{}, err
		}
	}

	if reconcilerCtx.ForceRequeue {
		return reconcile.Result{RequeueAfter: time.Second}, nil
	}

	interval := r.periodicInterval(obj, reconcilerCtx.ReconcileInterval)
	return reconcile.Result{RequeueAfter: retryRepeatedFailures(ctx, failures, interval)}, nil
}

// conditionFailure is a hard error of one pass: the condition it found and
// the one it left.
type conditionFailure struct {
	previous, current Condition
}

func (f conditionFailure) repeated() bool {
	return f.previous.Equal(f.current) || restampOnly(f.previous, f.current)
}

// logNewFailures logs the conditions that changed to an error. An error that
// replaces another with the same reason is logged at V(1): a message that
// differs on every attempt would otherwise log on every pass.
func logNewFailures(ctx context.Context, failures []conditionFailure) {
	for _, f := range failures {
		if f.repeated() {
			continue
		}
		logger := log.FromContext(ctx)
		if f.previous.Status == f.current.Status && f.previous.Reason == f.current.Reason {
			logger = logger.V(1)
		}
		logger.Info("condition failed", "condition", f.current.Type, "error", f.current.Message)
	}
}

// retryRepeatedFailures returns when to retry conditions that failed with the
// error they already hold, or interval when there are none. A transition time
// is kept while the error stays the same, so waiting for the age of the newest
// one doubles the delay on every retry without remembering anything between
// passes, up to interval.
//
// Every failure here is a repeated one: a condition that changed forces a
// requeue before this is reached.
func retryRepeatedFailures(ctx context.Context, failures []conditionFailure, interval time.Duration) time.Duration {
	retryAfter := interval
	for _, f := range failures {
		age := time.Since(f.current.LastTransitionTime.Time)
		delay := min(wait.Jitter(min(max(age, time.Second), interval), 0.2), interval)
		retryAfter = min(retryAfter, delay)

		logger := log.FromContext(ctx)
		if age%repeatedErrorLogInterval+delay < repeatedErrorLogInterval {
			logger = logger.V(1)
		}
		logger.Info("condition still failing", "condition", f.current.Type, "error", f.current.Message,
			"since", f.current.LastTransitionTime.Time, "retryAfter", delay)
	}
	return retryAfter
}

func (r *ConditionedReconciler[T]) periodicInterval(obj T, fallback time.Duration) time.Duration {
	if r.readyRequeueInterval != nil && obj.GetDeletionTimestamp().IsZero() {
		ready := obj.ConditionedStatus().GetCondition(TypeReady)
		if ready.Status == ConditionTrue &&
			(ready.ObservedGeneration == 0 || ready.ObservedGeneration == obj.GetGeneration()) {
			if interval := r.readyRequeueInterval(obj); interval > 0 {
				return interval
			}
		}
	}
	return fallback
}

func (r *ConditionedReconciler[T]) patchStatus(ctx context.Context, original, obj T, optimisticLock bool) error {
	patch := client.MergeFrom(original)
	data, err := patch.Data(obj)
	if err != nil {
		return err
	}
	// Scale counters are recomputed on every pass. Sending an empty
	// status patch still consumes API capacity for each Ready workload.
	if string(data) == "{}" {
		return nil
	}
	if !optimisticLock {
		return r.client.Status().Patch(ctx, obj, patch)
	}
	err = r.client.Status().Patch(ctx, obj, client.MergeFromWithOptions(original, client.MergeFromWithOptimisticLock{}))
	if !apierrors.IsConflict(err) || r.conflictReader == nil {
		return err
	}
	for range statusConflictAttempts {
		if err = r.reapplyStatus(ctx, original, obj); !apierrors.IsConflict(err) || errors.Is(err, errStaleVerdict) {
			return err
		}
	}
	return err
}

// reapplyStatus patches the pass's status changes onto a fresh read of the
// same object, locked to that read's resource version.
func (r *ConditionedReconciler[T]) reapplyStatus(ctx context.Context, original, obj T) error {
	fresh := original.DeepCopyObject().(T)
	if err := r.conflictReader.Get(ctx, client.ObjectKeyFromObject(original), fresh); err != nil {
		return err
	}
	if fresh.GetUID() != original.GetUID() {
		// A same-name replacement: what this pass concluded is about another
		// object. Report it as the conflict it is so the pass is requeued.
		return apierrors.NewConflict(schema.GroupResource{Group: fresh.GetObjectKind().GroupVersionKind().Group},
			fresh.GetName(), errors.New("object was replaced during reconcile"))
	}
	if r.conflictRebase != nil && !r.conflictRebase(fresh, obj) {
		return errStaleVerdict
	}
	data, err := client.MergeFrom(original).Data(obj)
	if err != nil {
		return err
	}
	var body map[string]any
	if err := json.Unmarshal(data, &body); err != nil {
		return err
	}
	if len(body) == 0 {
		return nil
	}
	metadata, _ := body["metadata"].(map[string]any)
	if metadata == nil {
		metadata = map[string]any{}
	}
	metadata["resourceVersion"] = fresh.GetResourceVersion()
	body["metadata"] = metadata
	if data, err = json.Marshal(body); err != nil {
		return err
	}
	return r.client.Status().Patch(ctx, obj, client.RawPatch(types.MergePatchType, data))
}
