# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

curl --get --include "https://api.example.com/v2/org/{tenant-org-name}/nico/subnet" \
--data-urlencode "vpcId=f466a2d5-5820-4824-a845-3218fdff801b" \
--data-urlencode "query=demo-ipv4-subnet" \
--data-urlencode "pageNumber=1" --data-urlencode "pageSize=100" \
--data-urlencode "orderBy=CREATED_ASC" \
-H "Accept: application/json" --header @- <<EOF
Authorization: Bearer ${TOKEN}
EOF
