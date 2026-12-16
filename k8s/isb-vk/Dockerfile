FROM golang:1.26 AS build
WORKDIR /src
COPY go.mod go.sum ./
RUN go mod download
COPY *.go ./
RUN CGO_ENABLED=0 go build -trimpath -o /isb-vk .

FROM gcr.io/distroless/static-debian13:nonroot
COPY --from=build /isb-vk /isb-vk
ENTRYPOINT ["/isb-vk"]
COPY --from=busybox:musl /bin/busybox /busybox
