import { api } from '@/api/client'

/** 从 Content-Disposition 里取文件名（优先 RFC 5987 的 filename*）。 */
function filenameFrom(header: string | null, fallback: string) {
  if (!header) return fallback
  const star = /filename\*=UTF-8''([^;]+)/i.exec(header)
  if (star) {
    try {
      return decodeURIComponent(star[1])
    } catch {
      /* fall through to the ascii fallback */
    }
  }
  const plain = /filename="?([^";]+)"?/i.exec(header)
  return plain ? plain[1] : fallback
}

function saveBlob(blob: Blob, name: string) {
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = name
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

/**
 * 带会话 token 下载一个导出接口（文档 / 目录 ZIP），
 * 文件名以服务端返回的 Content-Disposition 为准。
 */
export async function downloadExport(url: string, fallbackName: string) {
  const resp = await api.getRaw(url)
  const blob = await resp.blob()
  saveBlob(blob, filenameFrom(resp.headers.get('content-disposition'), fallbackName))
}
