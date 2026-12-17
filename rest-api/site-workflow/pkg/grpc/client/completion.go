// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package client

import (
	"context"
	"slices"

	"google.golang.org/grpc"
)

// rpcFinishOption reports the RPC's completion with the context it was issued
// under, so the callback can log with the caller's workflow and trace fields.
// A dial-level OnFinish option has no access to that context.
func rpcFinishOption(ctx context.Context, onFinish func(context.Context, error)) grpc.CallOption {
	return grpc.OnFinish(func(err error) { onFinish(ctx, err) })
}

func newRPCFinishUnaryInterceptor(onFinish func(context.Context, error)) grpc.UnaryClientInterceptor {
	return func(ctx context.Context, method string, req, reply any, cc *grpc.ClientConn, invoker grpc.UnaryInvoker, opts ...grpc.CallOption) error {
		return invoker(ctx, method, req, reply, cc, append(slices.Clip(opts), rpcFinishOption(ctx, onFinish))...)
	}
}

func newRPCFinishStreamInterceptor(onFinish func(context.Context, error)) grpc.StreamClientInterceptor {
	return func(ctx context.Context, desc *grpc.StreamDesc, cc *grpc.ClientConn, method string, streamer grpc.Streamer, opts ...grpc.CallOption) (grpc.ClientStream, error) {
		return streamer(ctx, desc, cc, method, append(slices.Clip(opts), rpcFinishOption(ctx, onFinish))...)
	}
}
