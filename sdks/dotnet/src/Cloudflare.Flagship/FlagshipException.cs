using System.Net;

namespace Cloudflare.Flagship;

public enum FlagshipErrorCode
{
    FlagNotFound,
    BadRequest,
    InvalidContext,
    NetworkError,
    TimeoutError,
    ParseError,
    ProviderNotReady,
    General
}

/// <summary>An evaluation failure with a stable code and optional HTTP status.</summary>
public sealed class FlagshipException : Exception
{
    public FlagshipErrorCode Code { get; }
    public HttpStatusCode? StatusCode { get; }

    /// <summary>The OpenFeature-style errorCode from an HTTP error body, such as FLAG_NOT_FOUND, when present.</summary>
    public string? ServerErrorCode { get; }

    public FlagshipException(FlagshipErrorCode code, string message,
        HttpStatusCode? statusCode = null, Exception? innerException = null, string? serverErrorCode = null)
        : base(message, innerException)
    {
        Code = code;
        StatusCode = statusCode;
        ServerErrorCode = serverErrorCode;
    }
}
